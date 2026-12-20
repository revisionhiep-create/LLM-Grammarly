use std::cell::RefCell;
use std::ffi::c_void;
use std::mem::size_of;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr::null_mut;
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::core::{w, Interface, PCSTR, PCWSTR};
use windows::Win32::Foundation::{
    FreeLibrary, GetLastError, BOOL, COLORREF, ERROR_CLASS_ALREADY_EXISTS, HWND, LPARAM, LRESULT,
    POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, ClientToScreen, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW,
    CreatePen, CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, EndPaint, FillRect,
    GetMonitorInfoW, GetTextExtentPoint32W, InvalidateRect, MonitorFromRect, MonitorFromWindow,
    PtInRect, RoundRect, SelectObject, SetBkMode, SetTextColor, UpdateWindow, CLIP_DEFAULT_PRECIS,
    CLEARTYPE_QUALITY, DEFAULT_CHARSET, DEFAULT_PITCH, DT_CENTER, DT_NOPREFIX, DT_SINGLELINE,
    DT_VCENTER, FF_SWISS, FW_NORMAL, FW_SEMIBOLD, HBRUSH, HFONT, HGDIOBJ, MONITORINFO,
    MONITOR_DEFAULTTONEAREST, PAINTSTRUCT, PS_SOLID, SRCCOPY, TRANSPARENT,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::System::Ole::{SafeArrayAccessData, SafeArrayDestroy, SafeArrayUnaccessData};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, CUIAutomation8, IUIAutomation, IUIAutomation2, IUIAutomationTextPattern2,
    UIA_TextPattern2Id,
};
use windows::Win32::UI::Input::{
    GetRawInputData, RegisterRawInputDevices, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER,
    RIDEV_INPUTSINK, RIDEV_REMOVE, RID_INPUT, RIM_TYPEKEYBOARD, RIM_TYPEMOUSE,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, MOD_NOREPEAT, VIRTUAL_KEY, VK_CONTROL, VK_ESCAPE,
    VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN,
    VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetAncestor, GetClientRect,
    GetCursorPos, GetForegroundWindow, GetGUIThreadInfo, GetMessageW, GetWindowLongPtrW,
    GetWindowRect, GetWindowThreadProcessId, IsWindow, KillTimer, LoadCursorW, PostMessageW,
    PostQuitMessage, RegisterClassExW, SetCursor, SetTimer, SetWindowLongPtrW, SetWindowPos,
    ShowWindow, SystemParametersInfoW, TranslateMessage, CS_DROPSHADOW, CS_HREDRAW, CS_VREDRAW,
    GA_ROOTOWNER, GUITHREADINFO, GWLP_USERDATA, HICON, IDC_ARROW, IDC_HAND, MA_NOACTIVATE, MSG,
    RI_MOUSE_LEFT_BUTTON_DOWN, RI_MOUSE_MIDDLE_BUTTON_DOWN, RI_MOUSE_RIGHT_BUTTON_DOWN,
    SPI_GETWORKAREA, SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_HIDE, WM_APP, WM_CLOSE, WM_CREATE,
    WM_DESTROY, WM_ERASEBKGND, WM_HOTKEY, WM_INPUT, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_PAINT, WM_SETCURSOR, WM_TIMER, WNDCLASSEXW, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use crate::config::DiffPopupDismiss;
use crate::doc_review::{compute_word_diff, DiffOp};
use crate::llm::TokenLimitKind;

const POPUP_MAX_WIDTH_DIP: i32 = 520;
const POPUP_MIN_WIDTH_DIP: i32 = 300;

const TIMER_ID: usize = 1;
const ESC_HOTKEY_ID: i32 = 9001;
const WM_APP_SHOW: u32 = WM_APP + 60;
const WM_APP_DISMISS: u32 = WM_APP + 61;
const WM_APP_SHUTDOWN: u32 = WM_APP + 62;

const UIA_CARET_TIMEOUT: Duration = Duration::from_millis(120);
const UIA_CONNECT_TIMEOUT_MS: u32 = 120;
const UIA_TRANSACTION_TIMEOUT_MS: u32 = 200;

const WHEEL_DELTA_STEP: i32 = 120;
const WHEEL_FLIP_COOLDOWN: Duration = Duration::from_millis(120);
const RAW_WHEEL_DEDUP_WINDOW: Duration = Duration::from_millis(80);

fn consume_wheel_delta(
    accum: &mut i32,
    last_flip: &mut Option<Instant>,
    delta: i16,
    now: Instant,
) -> Option<i32> {
    if delta == 0 {
        return None;
    }
    if last_flip.is_some_and(|t| now.saturating_duration_since(t) < WHEEL_FLIP_COOLDOWN) {
        *accum = 0;
        return None;
    }
    if (*accum > 0 && delta < 0) || (*accum < 0 && delta > 0) {
        *accum = 0;
    }
    *accum = accum.saturating_add(delta as i32);
    if accum.abs() >= WHEEL_DELTA_STEP {
        let step = if *accum < 0 { 1 } else { -1 };
        *accum = 0;
        *last_flip = Some(now);
        Some(step)
    } else {
        None
    }
}

fn lock_unpoisoned<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffSegmentKind {
    Equal = 0,
    Delete = 1,
    Insert = 2,
    Ellipsis = 3,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffSegment {
    pub kind: DiffSegmentKind,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffPage {
    pub segments: Vec<DiffSegment>,
    pub change_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactDiff {
    pub pages: Vec<DiffPage>,
    pub change_count: usize,
    pub duration_ms: u64,
}

fn normalize_for_popup(s: &str) -> String {
    s.replace("\r\n", " ").replace(['\r', '\n', '\t'], " ")
}

fn push_segment(out: &mut Vec<DiffSegment>, kind: DiffSegmentKind, text: &str) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = out.last_mut() {
        if last.kind == kind {
            last.text.push_str(text);
            return;
        }
    }
    out.push(DiffSegment {
        kind,
        text: text.to_string(),
    });
}

fn emit_trimmed_edit_segment(out: &mut Vec<DiffSegment>, kind: DiffSegmentKind, text: &str) {
    if text.is_empty() {
        return;
    }
    let trimmed_start = text.trim_start();
    if trimmed_start.is_empty() {
        // Ignore deleted extra spaces; collapse inserted pure whitespace unless needed cleanly.
        if kind == DiffSegmentKind::Insert && out.last().is_none_or(|s| !s.text.ends_with(' ')) {
            push_segment(out, DiffSegmentKind::Equal, " ");
        }
        return;
    }
    let lead_len = text.len() - trimmed_start.len();
    let core = trimmed_start.trim_end();
    let trail_start = lead_len + core.len();
    if lead_len > 0 {
        push_segment(out, DiffSegmentKind::Equal, &text[..lead_len]);
    }
    push_segment(out, kind, core);
    if trail_start < text.len() {
        push_segment(out, DiffSegmentKind::Equal, &text[trail_start..]);
    }
}

fn split_nonempty_paragraphs(s: &str) -> Vec<&str> {
    s.split('\n')
        .filter(|line| !line.trim().is_empty())
        .collect()
}

fn count_meaningful_hunks(ops: &[DiffOp]) -> usize {
    let mut change_count = 0usize;
    let mut in_change = false;
    let mut hunk_has_non_ws = false;
    for op in ops {
        match op {
            DiffOp::Equal(_) => {
                if in_change && hunk_has_non_ws {
                    change_count += 1;
                }
                in_change = false;
                hunk_has_non_ws = false;
            }
            DiffOp::Delete(s) | DiffOp::Insert(s) => {
                in_change = true;
                if !s.trim().is_empty() {
                    hunk_has_non_ws = true;
                }
            }
        }
    }
    if in_change && hunk_has_non_ws {
        change_count += 1;
    }
    change_count
}

pub type ParagraphDiff = (usize, Vec<DiffOp>, usize);

pub fn build_paragraph_diffs(
    original: &str,
    fixed: &str,
) -> (Vec<ParagraphDiff>, usize, usize) {
    let orig_lines = original.replace("\r\n", "\n").replace('\r', "\n");
    let fixed_lines = fixed.replace("\r\n", "\n").replace('\r', "\n");
    let orig_paras = split_nonempty_paragraphs(&orig_lines);
    let fixed_paras = split_nonempty_paragraphs(&fixed_lines);
    let total_paragraphs = orig_paras.len().max(fixed_paras.len()).max(1);

    let pairs: Vec<(usize, String, String)> = if orig_paras.is_empty() && fixed_paras.is_empty() {
        vec![(1, normalize_for_popup(original), normalize_for_popup(fixed))]
    } else if orig_paras.len() == fixed_paras.len() {
        orig_paras
            .iter()
            .zip(fixed_paras.iter())
            .enumerate()
            .map(|(i, (o, f))| (i + 1, normalize_for_popup(o), normalize_for_popup(f)))
            .collect()
    } else {
        let min_len = orig_paras.len().min(fixed_paras.len());
        let mut prefix = 0usize;
        while prefix < min_len && orig_paras[prefix].trim() == fixed_paras[prefix].trim() {
            prefix += 1;
        }
        let mut suffix = 0usize;
        while suffix < (min_len - prefix)
            && orig_paras[orig_paras.len() - 1 - suffix].trim()
                == fixed_paras[fixed_paras.len() - 1 - suffix].trim()
        {
            suffix += 1;
        }
        let mid_orig = &orig_paras[prefix..orig_paras.len() - suffix];
        let mid_fixed = &fixed_paras[prefix..fixed_paras.len() - suffix];
        if mid_orig.is_empty() && mid_fixed.is_empty() {
            Vec::new()
        } else {
            vec![(
                prefix + 1,
                normalize_for_popup(&mid_orig.join(" ")),
                normalize_for_popup(&mid_fixed.join(" ")),
            )]
        }
    };

    let mut changed = Vec::new();
    let mut total_changes = 0usize;
    for (para_num, orig_p, fixed_p) in pairs {
        if orig_p.trim() == fixed_p.trim() {
            continue;
        }
        let ops = compute_word_diff(&orig_p, &fixed_p);
        let changes = count_meaningful_hunks(&ops);
        if changes > 0 {
            total_changes += changes;
            changed.push((para_num, ops, changes));
        }
    }
    (changed, total_paragraphs, total_changes)
}

fn segments_from_ops(ops: &[DiffOp]) -> Vec<DiffSegment> {
    let mut segments: Vec<DiffSegment> = Vec::new();
    for op in ops {
        match op {
            DiffOp::Equal(s) => push_segment(&mut segments, DiffSegmentKind::Equal, s),
            DiffOp::Delete(s) => emit_trimmed_edit_segment(&mut segments, DiffSegmentKind::Delete, s),
            DiffOp::Insert(s) => emit_trimmed_edit_segment(&mut segments, DiffSegmentKind::Insert, s),
        }
    }
    segments
}

pub fn build_compact_diff_runs(original: &str, fixed: &str) -> CompactDiff {
    let (changed_paras, _total_paras, total_changes) = build_paragraph_diffs(original, fixed);
    if changed_paras.is_empty() || total_changes == 0 {
        return CompactDiff {
            pages: Vec::new(),
            change_count: 0,
            duration_ms: 0,
        };
    }

    let mut pages = Vec::new();
    for (_para_num, ops, para_changes) in changed_paras {
        let segments = segments_from_ops(&ops);
        if !segments
            .iter()
            .any(|s| matches!(s.kind, DiffSegmentKind::Delete | DiffSegmentKind::Insert))
        {
            continue;
        }
        pages.push(DiffPage {
            segments,
            change_count: para_changes.max(1),
        });
    }

    if pages.is_empty() {
        return CompactDiff {
            pages: Vec::new(),
            change_count: 0,
            duration_ms: 0,
        };
    }

    let duration_ms = (4000u64 + (total_changes.saturating_sub(1) as u64) * 600).clamp(4000, 8000);
    CompactDiff {
        pages,
        change_count: total_changes,
        duration_ms,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PopupNoticeTone {
    Success = 0,
    Warning = 1,
}

pub fn format_token_count(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (digits.len() - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

pub fn format_token_limit_popup_message(
    kind: TokenLimitKind,
    input_tokens: usize,
    max_input_tokens: usize,
    highlighted_only: bool,
) -> (String, String) {
    let input_str = format_token_count(input_tokens);
    let title = if max_input_tokens > 0 {
        format!(
            "Text too long ({input_str} / ~{} tokens)",
            format_token_count(max_input_tokens)
        )
    } else {
        format!("Text too long ({input_str} tokens)")
    };

    let body = match (kind, highlighted_only) {
        (TokenLimitKind::InputTooLong, false) => {
            "This text exceeds Live Fix's token limit. Try highlighting a shorter section and pressing your hotkey, or use Review Docs."
        }
        (TokenLimitKind::InputTooLong, true) => {
            "This selection exceeds Live Fix's token limit. Try highlighting a shorter section or using Review Docs."
        }
        (TokenLimitKind::OutputTruncated, false) => {
            "Live Fix hit its token limit before finishing. Try highlighting a shorter section and pressing your hotkey, or use Review Docs."
        }
        (TokenLimitKind::OutputTruncated, true) => {
            "Live Fix hit its token limit before finishing. Try highlighting a shorter section or using Review Docs."
        }
    };

    (title, body.to_string())
}

pub fn format_skipped_popup_message(reason: &str) -> (String, String) {
    (
        "No changes made".to_string(),
        format!("Kept your original text because the model output looked unexpected ({reason})."),
    )
}

pub fn diff_popup_header_left(change_count: usize, undo_shortcut: &str) -> String {
    let count_lbl = if change_count == 1 {
        "1 fix".to_string()
    } else {
        format!("{change_count} fixes")
    };
    format!("{count_lbl} · {undo_shortcut} to undo")
}

#[derive(Clone)]
enum PopupContent {
    Diff {
        original: String,
        diff: CompactDiff,
    },
    Notice {
        tone: PopupNoticeTone,
        title: String,
        message: String,
    },
}

#[derive(Clone)]
struct ShowRequest {
    content: PopupContent,
    auto_dismiss_ms: Option<u64>,
    dark_mode: bool,
    source_hwnd: isize,
}

struct UiaRequest {
    src_rect: Option<RECT>,
    reply: mpsc::SyncSender<Option<RECT>>,
}

struct UiaSlot {
    busy: bool,
    shutdown: bool,
    pending: Option<UiaRequest>,
}

struct UiaSlotExitGuard {
    pair: Arc<(Mutex<UiaSlot>, Condvar)>,
}

impl Drop for UiaSlotExitGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.pair;
        let mut slot = lock_unpoisoned(lock);
        slot.shutdown = true;
        slot.busy = false;
        slot.pending = None;
        cvar.notify_all();
    }
}

struct UiaCaretWorker {
    pair: Arc<(Mutex<UiaSlot>, Condvar)>,
}

impl UiaCaretWorker {
    fn new() -> Self {
        let pair = Arc::new((
            Mutex::new(UiaSlot {
                busy: false,
                shutdown: false,
                pending: None,
            }),
            Condvar::new(),
        ));
        let pair_bg = Arc::clone(&pair);
        let spawned = thread::Builder::new()
            .name("diff-popup-uia".to_string())
            .spawn(move || {
                let _exit_guard = UiaSlotExitGuard {
                    pair: Arc::clone(&pair_bg),
                };
                unsafe {
                    let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
                    let _com_guard = com_ok.then_some(ComGuard);
                    let Some(uia) = create_uia_client() else {
                        return;
                    };
                    Self::worker_loop(&pair_bg, |src_rect| {
                        find_caret_via_uia_with(&uia, src_rect.as_ref())
                    });
                }
            });
        if spawned.is_err() {
            lock_unpoisoned(&pair.0).shutdown = true;
        }
        Self { pair }
    }

    #[cfg(test)]
    fn with_runner<F>(mut runner: F) -> Self
    where
        F: FnMut(Option<RECT>) -> Option<RECT> + Send + 'static,
    {
        let pair = Arc::new((
            Mutex::new(UiaSlot {
                busy: false,
                shutdown: false,
                pending: None,
            }),
            Condvar::new(),
        ));
        let pair_bg = Arc::clone(&pair);
        let spawned = thread::Builder::new()
            .name("diff-popup-uia-test".to_string())
            .spawn(move || {
                let _exit_guard = UiaSlotExitGuard {
                    pair: Arc::clone(&pair_bg),
                };
                Self::worker_loop(&pair_bg, &mut runner);
            });
        if spawned.is_err() {
            lock_unpoisoned(&pair.0).shutdown = true;
        }
        Self { pair }
    }

    fn worker_loop<F>(pair: &Arc<(Mutex<UiaSlot>, Condvar)>, mut runner: F)
    where
        F: FnMut(Option<RECT>) -> Option<RECT>,
    {
        let (lock, cvar) = &**pair;
        loop {
            let req = {
                let mut slot = lock_unpoisoned(lock);
                while !slot.shutdown && slot.pending.is_none() {
                    slot = cvar.wait(slot).unwrap_or_else(|e| e.into_inner());
                }
                if slot.shutdown {
                    return;
                }
                let req = slot.pending.take();
                if req.is_some() {
                    slot.busy = true;
                }
                req
            };
            let Some(req) = req else {
                continue;
            };
            let res = catch_unwind(AssertUnwindSafe(|| runner(req.src_rect)))
                .ok()
                .flatten();
            let _ = req.reply.try_send(res);
            let mut slot = lock_unpoisoned(lock);
            slot.busy = false;
        }
    }

    fn query_caret(&self, src_rect: Option<RECT>, timeout: Duration) -> Option<RECT> {
        let (lock, cvar) = &*self.pair;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        {
            let mut slot = lock_unpoisoned(lock);
            if slot.busy || slot.shutdown || slot.pending.is_some() {
                return None;
            }
            slot.pending = Some(UiaRequest {
                src_rect,
                reply: reply_tx,
            });
            cvar.notify_one();
        }
        reply_rx.recv_timeout(timeout).ok().flatten()
    }

    fn shutdown(&self) {
        let (lock, cvar) = &*self.pair;
        let mut slot = lock_unpoisoned(lock);
        slot.shutdown = true;
        slot.pending = None;
        cvar.notify_all();
    }
}

impl Drop for UiaCaretWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn spawn_popup_thread(
    pending_show: &Arc<Mutex<Option<ShowRequest>>>,
    on_expand: &Arc<dyn Fn() + Send + Sync>,
    uia_worker: &Arc<UiaCaretWorker>,
) -> (isize, Option<JoinHandle<()>>) {
    let pending_thread = Arc::clone(pending_show);
    let expand_thread = Arc::clone(on_expand);
    let uia_thread = Arc::clone(uia_worker);
    let (ready_tx, ready_rx) = mpsc::channel();

    let join = thread::Builder::new()
        .name("diff-popup".to_string())
        .spawn(move || {
            popup_thread_main(pending_thread, expand_thread, uia_thread, ready_tx);
        })
        .ok();

    let hwnd_raw = if join.is_some() {
        ready_rx.recv_timeout(Duration::from_secs(2)).unwrap_or(0)
    } else {
        0
    };
    (hwnd_raw, join)
}

pub struct DiffPopupHandle {
    hwnd_raw: isize,
    pending_show: Arc<Mutex<Option<ShowRequest>>>,
    on_expand: Arc<dyn Fn() + Send + Sync>,
    uia_worker: Arc<UiaCaretWorker>,
    join: Option<JoinHandle<()>>,
}

impl DiffPopupHandle {
    pub fn new(on_expand: Arc<dyn Fn() + Send + Sync>) -> Self {
        let pending_show = Arc::new(Mutex::new(None));
        let uia_worker = Arc::new(UiaCaretWorker::new());
        let (hwnd_raw, join) = spawn_popup_thread(&pending_show, &on_expand, &uia_worker);

        Self {
            hwnd_raw,
            pending_show,
            on_expand,
            uia_worker,
            join,
        }
    }

    fn is_window_alive(&self) -> bool {
        if self.hwnd_raw == 0 {
            return false;
        }
        let thread_running = self.join.as_ref().is_some_and(|j| !j.is_finished());
        thread_running && unsafe { IsWindow(HWND(self.hwnd_raw as *mut c_void)).as_bool() }
    }

    fn ensure_alive(&mut self) -> bool {
        if self.is_window_alive() {
            return true;
        }
        if self.hwnd_raw != 0 {
            unsafe {
                let hwnd = HWND(self.hwnd_raw as *mut c_void);
                if IsWindow(hwnd).as_bool() {
                    let _ = PostMessageW(hwnd, WM_APP_SHUTDOWN, WPARAM(0), LPARAM(0));
                }
            }
            self.hwnd_raw = 0;
        }
        if let Some(join) = self.join.take() {
            if join.is_finished() {
                let _ = join.join();
            }
        }
        let (hwnd_raw, join) =
            spawn_popup_thread(&self.pending_show, &self.on_expand, &self.uia_worker);
        self.hwnd_raw = hwnd_raw;
        self.join = join;
        self.is_window_alive()
    }

    fn enqueue_show(&mut self, req: ShowRequest) {
        if !self.ensure_alive() {
            return;
        }
        *lock_unpoisoned(&self.pending_show) = Some(req.clone());
        let posted = unsafe {
            PostMessageW(
                HWND(self.hwnd_raw as *mut c_void),
                WM_APP_SHOW,
                WPARAM(0),
                LPARAM(0),
            )
            .is_ok()
        };
        if !posted {
            self.hwnd_raw = 0;
            if self.ensure_alive() {
                *lock_unpoisoned(&self.pending_show) = Some(req);
                unsafe {
                    let _ = PostMessageW(
                        HWND(self.hwnd_raw as *mut c_void),
                        WM_APP_SHOW,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
        }
    }

    pub fn show(
        &mut self,
        original: String,
        fixed: String,
        dark_mode: bool,
        source_window: isize,
        dismiss_mode: DiffPopupDismiss,
    ) {
        let diff = build_compact_diff_runs(&original, &fixed);
        if diff.change_count == 0 || diff.pages.is_empty() {
            return;
        }
        let auto_dismiss_ms = dismiss_mode.resolve_duration_ms(diff.duration_ms);
        self.enqueue_show(ShowRequest {
            content: PopupContent::Diff { original, diff },
            auto_dismiss_ms,
            dark_mode,
            source_hwnd: source_window,
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show_notice(
        &mut self,
        tone: PopupNoticeTone,
        title: impl Into<String>,
        message: impl Into<String>,
        default_duration_ms: u64,
        dark_mode: bool,
        source_window: isize,
        dismiss_mode: DiffPopupDismiss,
    ) {
        let title = title.into();
        let message = message.into();
        if title.trim().is_empty() && message.trim().is_empty() {
            return;
        }
        let auto_dismiss_ms = dismiss_mode.resolve_duration_ms(default_duration_ms);
        self.enqueue_show(ShowRequest {
            content: PopupContent::Notice {
                tone,
                title,
                message,
            },
            auto_dismiss_ms,
            dark_mode,
            source_hwnd: source_window,
        });
    }

    pub fn dismiss(&self) {
        *lock_unpoisoned(&self.pending_show) = None;
        if self.hwnd_raw == 0 {
            return;
        }
        let hwnd = HWND(self.hwnd_raw as *mut c_void);
        unsafe {
            if IsWindow(hwnd).as_bool() {
                let _ = PostMessageW(hwnd, WM_APP_DISMISS, WPARAM(0), LPARAM(0));
            }
        }
    }

    pub fn shutdown(&mut self) {
        *lock_unpoisoned(&self.pending_show) = None;
        if self.hwnd_raw != 0 {
            let hwnd = HWND(self.hwnd_raw as *mut c_void);
            unsafe {
                if IsWindow(hwnd).as_bool() {
                    let _ = PostMessageW(hwnd, WM_APP_SHUTDOWN, WPARAM(0), LPARAM(0));
                }
            }
            self.hwnd_raw = 0;
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
        self.uia_worker.shutdown();
    }
}

impl Drop for DiffPopupHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[derive(Clone)]
struct DrawWord {
    text: String,
    kind: DiffSegmentKind,
}

#[derive(Clone)]
struct PlacedRun {
    rect: RECT,
    pill_rect: RECT,
    text: String,
    kind: DiffSegmentKind,
}

#[derive(Clone, Copy)]
struct PopupPalette {
    bg: COLORREF,
    border: COLORREF,
    text_primary: COLORREF,
    text_muted: COLORREF,
    dot_ready: COLORREF,
    dot_warning: COLORREF,
    btn_bg: COLORREF,
    btn_border: COLORREF,
    del_bg: COLORREF,
    del_fg: COLORREF,
    ins_bg: COLORREF,
    ins_fg: COLORREF,
}

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

impl PopupPalette {
    fn for_mode(dark: bool) -> Self {
        if dark {
            Self {
                bg: rgb(31, 30, 28),          // #1F1E1C
                border: rgb(66, 64, 60),      // #42403C
                text_primary: rgb(242, 240, 234),
                text_muted: rgb(176, 174, 165),
                dot_ready: rgb(92, 166, 116),
                dot_warning: rgb(235, 172, 74),
                btn_bg: rgb(43, 42, 39),
                btn_border: rgb(74, 72, 68),
                del_bg: rgb(62, 34, 33),
                del_fg: rgb(240, 138, 130),
                ins_bg: rgb(32, 49, 38),
                ins_fg: rgb(134, 212, 161),
            }
        } else {
            Self {
                bg: rgb(250, 249, 245),       // #FAF9F5
                border: rgb(209, 207, 197),   // #D1CFC5
                text_primary: rgb(20, 20, 19),
                text_muted: rgb(94, 93, 89),
                dot_ready: rgb(63, 133, 88),
                dot_warning: rgb(198, 124, 24),
                btn_bg: rgb(237, 235, 226),
                btn_border: rgb(209, 207, 197),
                del_bg: rgb(250, 230, 228),
                del_fg: rgb(181, 51, 51),
                ins_bg: rgb(230, 243, 234),
                ins_fg: rgb(43, 114, 69),
            }
        }
    }
}

struct PopupState {
    pending_show: Arc<Mutex<Option<ShowRequest>>>,
    on_expand: Arc<dyn Fn() + Send + Sync>,
    uia_worker: Arc<UiaCaretWorker>,
    visible: bool,
    dark_mode: bool,
    is_notice: bool,
    notice_tone: PopupNoticeTone,
    notice_title: String,
    notice_body: String,
    original_text: String,
    diff: CompactDiff,
    page_index: usize,
    source_hwnd: HWND,
    shown_at: Instant,
    last_tick: Instant,
    remaining_ms: Option<u64>,
    was_hovered: bool,
    copied_until: Option<Instant>,
    last_wheel_flip: Option<Instant>,
    last_raw_wheel_at: Option<Instant>,
    wheel_accum: i32,
    raw_input_active: bool,
    esc_hotkey_active: bool,
    timer_active: bool,
    prev_btn_rect: RECT,
    next_btn_rect: RECT,
    page_label_rect: RECT,
    copy_btn_rect: RECT,
    expand_btn_rect: RECT,
    close_btn_rect: RECT,
    placed_runs: Vec<PlacedRun>,
    popup_size: (i32, i32),
    dpi: i32,
}

impl PopupState {
    fn new(
        pending_show: Arc<Mutex<Option<ShowRequest>>>,
        on_expand: Arc<dyn Fn() + Send + Sync>,
        uia_worker: Arc<UiaCaretWorker>,
    ) -> Self {
        let now = Instant::now();
        Self {
            pending_show,
            on_expand,
            uia_worker,
            visible: false,
            dark_mode: true,
            is_notice: false,
            notice_tone: PopupNoticeTone::Success,
            notice_title: String::new(),
            notice_body: String::new(),
            original_text: String::new(),
            diff: CompactDiff {
                pages: Vec::new(),
                change_count: 0,
                duration_ms: 0,
            },
            page_index: 0,
            source_hwnd: HWND::default(),
            shown_at: now,
            last_tick: now,
            remaining_ms: None,
            was_hovered: false,
            copied_until: None,
            last_wheel_flip: None,
            last_raw_wheel_at: None,
            wheel_accum: 0,
            raw_input_active: false,
            esc_hotkey_active: false,
            timer_active: false,
            prev_btn_rect: RECT::default(),
            next_btn_rect: RECT::default(),
            page_label_rect: RECT::default(),
            copy_btn_rect: RECT::default(),
            expand_btn_rect: RECT::default(),
            close_btn_rect: RECT::default(),
            placed_runs: Vec::new(),
            popup_size: (320, 96),
            dpi: 96,
        }
    }
}

struct ComGuard;

impl Drop for ComGuard {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}

fn wide_slice(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

fn scale_px(dip: i32, dpi: i32) -> i32 {
    ((dip * dpi) + 48) / 96
}

fn query_window_dpi(hwnd: HWND) -> i32 {
    unsafe {
        if let Ok(huser) = GetModuleHandleW(w!("user32.dll")) {
            if let Some(proc) = GetProcAddress(huser, PCSTR(c"GetDpiForWindow".as_ptr().cast::<u8>())) {
                let func: unsafe extern "system" fn(HWND) -> u32 = std::mem::transmute(proc);
                let d = func(hwnd);
                if (96..=384).contains(&d) {
                    return d as i32;
                }
            }
        }
    }
    96
}

fn apply_rounded_corners(hwnd: HWND) {
    unsafe {
        if let Ok(hdwm) = LoadLibraryW(w!("dwmapi.dll")) {
            if let Some(proc) = GetProcAddress(hdwm, PCSTR(c"DwmSetWindowAttribute".as_ptr().cast::<u8>())) {
                let func: unsafe extern "system" fn(HWND, u32, *const c_void, u32) -> i32 =
                    std::mem::transmute(proc);
                let pref: u32 = 2; // DWMWCP_ROUND
                let _ = func(hwnd, 33, (&pref as *const u32).cast::<c_void>(), 4);
            }
            let _ = FreeLibrary(hdwm);
        }
    }
}

unsafe fn make_ui_font(height_px: i32, bold: bool, strikeout: bool) -> HFONT {
    CreateFontW(
        -height_px,
        0,
        0,
        0,
        if bold { FW_SEMIBOLD.0 } else { FW_NORMAL.0 } as i32,
        0,
        0,
        if strikeout { 1 } else { 0 },
        DEFAULT_CHARSET.0 as u32,
        OUT_DEFAULT_PRECIS(),
        CLIP_DEFAULT_PRECIS.0 as u32,
        CLEARTYPE_QUALITY.0 as u32,
        (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
        w!("Segoe UI"),
    )
}

#[inline]
const fn out_default_precis_val() -> u32 {
    0
}

#[allow(non_snake_case)]
#[inline]
const fn OUT_DEFAULT_PRECIS() -> u32 {
    out_default_precis_val()
}

fn split_for_wrapping(segments: &[DiffSegment]) -> Vec<DrawWord> {
    let mut words = Vec::new();
    for seg in segments {
        let mut start = 0usize;
        for (idx, ch) in seg.text.char_indices() {
            if ch == ' ' {
                if idx > start {
                    words.push(DrawWord {
                        text: seg.text[start..idx].to_string(),
                        kind: seg.kind,
                    });
                }
                words.push(DrawWord {
                    text: " ".to_string(),
                    kind: seg.kind,
                });
                start = idx + 1;
            }
        }
        if start < seg.text.len() {
            words.push(DrawWord {
                text: seg.text[start..].to_string(),
                kind: seg.kind,
            });
        }
    }
    words
}

unsafe fn measure_text(hdc: windows::Win32::Graphics::Gdi::HDC, font: HFONT, text: &str) -> (i32, i32) {
    let old = SelectObject(hdc, HGDIOBJ(font.0));
    let wtext = wide_slice(text);
    let mut sz = windows::Win32::Foundation::SIZE::default();
    if !wtext.is_empty() {
        let _ = GetTextExtentPoint32W(hdc, &wtext, &mut sz);
    }
    SelectObject(hdc, old);
    (sz.cx, sz.cy)
}

unsafe fn compute_popup_layout(hwnd: HWND, state: &mut PopupState) {
    let dpi_target = if !state.source_hwnd.0.is_null() {
        state.source_hwnd
    } else {
        hwnd
    };
    let dpi = query_window_dpi(dpi_target);
    state.dpi = dpi;
    let pad_x = scale_px(14, dpi);
    let pad_top = scale_px(11, dpi);
    let pad_bottom = scale_px(12, dpi);
    let header_h = scale_px(24, dpi);
    let body_gap = scale_px(7, dpi);
    let line_gap = scale_px(5, dpi);
    let pill_pad_x = scale_px(4, dpi);
    let max_body_w = scale_px(POPUP_MAX_WIDTH_DIP, dpi) - pad_x * 2;
    let min_win_w = scale_px(POPUP_MIN_WIDTH_DIP, dpi);
    let work = monitor_work_area_for(state.source_hwnd, None);
    let max_panel_h = ((work.bottom - work.top) * 3 / 4).max(scale_px(260, dpi));
    let max_body_h = (max_panel_h - pad_top - header_h - body_gap - pad_bottom).max(scale_px(120, dpi));

    let hdc = windows::Win32::Graphics::Gdi::GetDC(hwnd);
    let mem_dc = CreateCompatibleDC(hdc);
    let font_hdr = make_ui_font(scale_px(12, dpi), true, false);
    let font_body = make_ui_font(scale_px(13, dpi), false, false);
    let font_bold = make_ui_font(scale_px(13, dpi), true, false);
    let font_strike = make_ui_font(scale_px(13, dpi), false, true);

    let total_pages = if state.is_notice {
        1
    } else {
        state.diff.pages.len().max(1)
    };
    if state.page_index >= total_pages {
        state.page_index = 0;
    }

    let copy_btn_w = if state.is_notice {
        0
    } else {
        let (copy_w, _) = measure_text(mem_dc, font_hdr, "Copy original");
        copy_w + scale_px(14, dpi)
    };
    let expand_btn_w = if state.is_notice { 0 } else { scale_px(22, dpi) };
    let close_btn_w = scale_px(22, dpi);
    let btn_gap = scale_px(5, dpi);

    let nav_arrow_w = scale_px(20, dpi);
    let page_lbl = format!("{}/{}", state.page_index + 1, total_pages);
    let (page_lbl_w_raw, _) = measure_text(mem_dc, font_hdr, &page_lbl);
    let page_lbl_w = page_lbl_w_raw + scale_px(6, dpi);
    let pager_total_w = if !state.is_notice && total_pages > 1 {
        nav_arrow_w + scale_px(2, dpi) + page_lbl_w + scale_px(2, dpi) + nav_arrow_w + scale_px(8, dpi)
    } else {
        0
    };

    let header_left = if state.is_notice {
        state.notice_title.clone()
    } else {
        diff_popup_header_left(state.diff.change_count, "Ctrl+Z")
    };
    let (hdr_left_w, _) = measure_text(mem_dc, font_hdr, &header_left);

    let min_header_w = if state.is_notice {
        scale_px(15, dpi) + hdr_left_w + scale_px(10, dpi) + close_btn_w
    } else {
        scale_px(15, dpi)
            + hdr_left_w
            + scale_px(10, dpi)
            + pager_total_w
            + copy_btn_w
            + btn_gap
            + expand_btn_w
            + btn_gap
            + close_btn_w
    };

    let notice_segments;
    let page_segments: &[DiffSegment] = if state.is_notice {
        notice_segments = vec![DiffSegment {
            kind: DiffSegmentKind::Equal,
            text: state.notice_body.clone(),
        }];
        &notice_segments
    } else {
        state
            .diff
            .pages
            .get(state.page_index)
            .map(|p| p.segments.as_slice())
            .unwrap_or(&[])
    };
    let words = split_for_wrapping(page_segments);
    let mut lines: Vec<Vec<(String, DiffSegmentKind, i32, i32)>> = vec![Vec::new()];
    let mut line_widths: Vec<i32> = vec![0];
    let mut line_h = scale_px(18, dpi);

    for word in words {
        if word.text == " " && lines.last().is_some_and(|l| l.is_empty()) {
            continue;
        }
        let font = match word.kind {
            DiffSegmentKind::Insert => font_bold,
            DiffSegmentKind::Delete => font_strike,
            DiffSegmentKind::Equal | DiffSegmentKind::Ellipsis => font_body,
        };
        let (tw, th) = measure_text(mem_dc, font, &word.text);
        line_h = line_h.max(th + scale_px(2, dpi));
        let extra = if matches!(word.kind, DiffSegmentKind::Delete | DiffSegmentKind::Insert)
            && word.text != " "
        {
            pill_pad_x * 2
        } else {
            0
        };
        let advance = tw + extra;
        let cur_w = *line_widths.last().unwrap_or(&0);
        if cur_w > 0 && word.text != " " && cur_w + advance > max_body_w {
            let next_body_h = (lines.len() as i32 + 1) * (line_h + line_gap) - line_gap;
            if next_body_h > max_body_h {
                if let Some(last_line) = lines.last_mut() {
                    let (ew, eh) = measure_text(mem_dc, font_body, " …");
                    line_h = line_h.max(eh + scale_px(2, dpi));
                    let last_w = line_widths.last_mut().unwrap();
                    if last_line
                        .last()
                        .is_none_or(|(_, k, _, _)| *k != DiffSegmentKind::Ellipsis)
                    {
                        while last_line.len() > 1 && *last_w + ew > max_body_w {
                            if let Some((_, _, rw, rextra)) = last_line.pop() {
                                *last_w -= rw + rextra;
                            }
                        }
                        last_line.push((" …".to_string(), DiffSegmentKind::Ellipsis, ew, 0));
                        *last_w += ew;
                    }
                }
                break;
            }
            lines.push(Vec::new());
            line_widths.push(0);
        }
        lines
            .last_mut()
            .unwrap()
            .push((word.text, word.kind, tw, extra));
        *line_widths.last_mut().unwrap() += advance;
    }

    let max_content_w = line_widths.iter().copied().max().unwrap_or(0);
    let win_w = (max_content_w + pad_x * 2)
        .max(min_header_w + pad_x * 2)
        .max(min_win_w)
        .min(scale_px(POPUP_MAX_WIDTH_DIP, dpi));

    let body_y = pad_top + header_h + body_gap;
    let mut placed = Vec::new();
    let mut y = body_y;
    for line in &lines {
        let mut x = pad_x;
        for (text, kind, tw, extra) in line {
            let adv = tw + extra;
            let text_rect = RECT {
                left: x + extra / 2,
                top: y,
                right: x + extra / 2 + tw,
                bottom: y + line_h,
            };
            let pill_rect = RECT {
                left: x,
                top: y - scale_px(1, dpi),
                right: x + adv,
                bottom: y + line_h + scale_px(1, dpi),
            };
            placed.push(PlacedRun {
                rect: text_rect,
                pill_rect,
                text: text.clone(),
                kind: *kind,
            });
            x += adv;
        }
        y += line_h + line_gap;
    }

    let total_h = (y - line_gap + pad_bottom).max(pad_top + header_h + pad_bottom + line_h);
    state.placed_runs = placed;
    state.popup_size = (win_w, total_h);

    let close_r = win_w - pad_x;
    state.close_btn_rect = RECT {
        left: close_r - close_btn_w,
        top: pad_top,
        right: close_r,
        bottom: pad_top + header_h,
    };
    if state.is_notice {
        state.expand_btn_rect = RECT::default();
        state.copy_btn_rect = RECT::default();
        state.prev_btn_rect = RECT::default();
        state.page_label_rect = RECT::default();
        state.next_btn_rect = RECT::default();
    } else {
        let expand_r = state.close_btn_rect.left - btn_gap;
        state.expand_btn_rect = RECT {
            left: expand_r - expand_btn_w,
            top: pad_top,
            right: expand_r,
            bottom: pad_top + header_h,
        };
        let copy_r = state.expand_btn_rect.left - btn_gap;
        state.copy_btn_rect = RECT {
            left: copy_r - copy_btn_w,
            top: pad_top,
            right: copy_r,
            bottom: pad_top + header_h,
        };
        if total_pages > 1 {
            let next_r = state.copy_btn_rect.left - scale_px(8, dpi);
            state.next_btn_rect = RECT {
                left: next_r - nav_arrow_w,
                top: pad_top,
                right: next_r,
                bottom: pad_top + header_h,
            };
            let lbl_r = state.next_btn_rect.left - scale_px(2, dpi);
            state.page_label_rect = RECT {
                left: lbl_r - page_lbl_w,
                top: pad_top,
                right: lbl_r,
                bottom: pad_top + header_h,
            };
            let prev_r = state.page_label_rect.left - scale_px(2, dpi);
            state.prev_btn_rect = RECT {
                left: prev_r - nav_arrow_w,
                top: pad_top,
                right: prev_r,
                bottom: pad_top + header_h,
            };
        } else {
            state.prev_btn_rect = RECT::default();
            state.page_label_rect = RECT::default();
            state.next_btn_rect = RECT::default();
        }
    }

    let _ = DeleteObject(HGDIOBJ(font_hdr.0));
    let _ = DeleteObject(HGDIOBJ(font_body.0));
    let _ = DeleteObject(HGDIOBJ(font_bold.0));
    let _ = DeleteObject(HGDIOBJ(font_strike.0));
    let _ = DeleteDC(mem_dc);
    let _ = windows::Win32::Graphics::Gdi::ReleaseDC(hwnd, hdc);
}

unsafe fn monitor_work_area_for(source_hwnd: HWND, probe_rect: Option<RECT>) -> RECT {
    let mut mi = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let hmon = if let Some(rc) = probe_rect {
        MonitorFromRect(&rc, MONITOR_DEFAULTTONEAREST)
    } else if !source_hwnd.0.is_null() {
        MonitorFromWindow(source_hwnd, MONITOR_DEFAULTTONEAREST)
    } else {
        MonitorFromWindow(HWND::default(), MONITOR_DEFAULTTONEAREST)
    };
    if GetMonitorInfoW(hmon, &mut mi).as_bool() {
        return mi.rcWork;
    }
    let mut work = RECT::default();
    if SystemParametersInfoW(
        SPI_GETWORKAREA,
        0,
        Some((&mut work as *mut RECT).cast::<c_void>()),
        Default::default(),
    )
    .is_ok()
    {
        return work;
    }
    RECT {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1080,
    }
}

fn rect_looks_plausible(rc: &RECT, bounds: Option<&RECT>) -> bool {
    let w = rc.right.saturating_sub(rc.left);
    let h = rc.bottom.saturating_sub(rc.top);
    if h <= 0 || h > 280 || !(0..=1200).contains(&w) {
        return false;
    }
    if let Some(b) = bounds {
        if rc.left < b.left.saturating_sub(80)
            || rc.right > b.right.saturating_add(80)
            || rc.top < b.top.saturating_sub(80)
            || rc.bottom > b.bottom.saturating_add(80)
        {
            return false;
        }
    }
    true
}

unsafe fn find_caret_via_gui(source_hwnd: HWND, src_rect: Option<&RECT>) -> Option<RECT> {
    if source_hwnd.0.is_null() {
        return None;
    }
    let tid = GetWindowThreadProcessId(source_hwnd, None);
    if tid == 0 {
        return None;
    }
    let mut gti = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    if GetGUIThreadInfo(tid, &mut gti).is_err() {
        return None;
    }
    if gti.hwndCaret.0.is_null() || gti.rcCaret.bottom <= gti.rcCaret.top {
        return None;
    }
    let mut tl = POINT {
        x: gti.rcCaret.left,
        y: gti.rcCaret.top,
    };
    let mut br = POINT {
        x: gti.rcCaret.right,
        y: gti.rcCaret.bottom,
    };
    if !ClientToScreen(gti.hwndCaret, &mut tl).as_bool()
        || !ClientToScreen(gti.hwndCaret, &mut br).as_bool()
    {
        return None;
    }
    let screen_rc = RECT {
        left: tl.x,
        top: tl.y,
        right: br.x,
        bottom: br.y,
    };
    rect_looks_plausible(&screen_rc, src_rect).then_some(screen_rc)
}

unsafe fn create_uia_client() -> Option<IUIAutomation> {
    if let Ok(uia2) =
        CoCreateInstance::<_, IUIAutomation2>(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)
    {
        let _ = uia2.SetConnectionTimeout(UIA_CONNECT_TIMEOUT_MS);
        let _ = uia2.SetTransactionTimeout(UIA_TRANSACTION_TIMEOUT_MS);
        if let Ok(uia) = uia2.cast::<IUIAutomation>() {
            return Some(uia);
        }
    }
    CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok()
}

unsafe fn read_and_destroy_bounding_rect_safearray(
    sa: *mut windows::Win32::System::Com::SAFEARRAY,
    src_rect: Option<&RECT>,
) -> (Option<RECT>, windows::core::Result<()>) {
    if sa.is_null() {
        return (None, Ok(()));
    }
    let mut result = None;
    let mut data_ptr: *mut c_void = null_mut();
    if SafeArrayAccessData(sa, &mut data_ptr).is_ok() {
        if !data_ptr.is_null() {
            let valid_shape = (*sa).cDims == 1 && (*sa).cbElements == size_of::<f64>() as u32;
            if valid_shape {
                let len = (*sa).rgsabound[0].cElements as usize;
                if len >= 4 {
                    let ptr = data_ptr as *const f64;
                    let l = std::ptr::read_unaligned(ptr.add(0));
                    let t = std::ptr::read_unaligned(ptr.add(1));
                    let w = std::ptr::read_unaligned(ptr.add(2));
                    let h = std::ptr::read_unaligned(ptr.add(3));
                    if l.is_finite()
                        && t.is_finite()
                        && w.is_finite()
                        && h.is_finite()
                        && l.abs() < 100_000.0
                        && t.abs() < 100_000.0
                        && (0.0..=1200.0).contains(&w)
                        && h > 0.0
                        && h < 280.0
                    {
                        let rc = RECT {
                            left: l.round() as i32,
                            top: t.round() as i32,
                            right: (l + w).round() as i32,
                            bottom: (t + h).round() as i32,
                        };
                        if rect_looks_plausible(&rc, src_rect) {
                            result = Some(rc);
                        }
                    }
                }
            }
        }
        // Always pair SafeArrayAccessData with SafeArrayUnaccessData even when pvData is null
        // (empty SAFEARRAY), otherwise SafeArrayDestroy fails with DISP_E_ARRAYISLOCKED and leaks.
        let _ = SafeArrayUnaccessData(sa);
    }
    let destroy_res = SafeArrayDestroy(sa);
    (result, destroy_res)
}

unsafe fn find_caret_via_uia_with(uia: &IUIAutomation, src_rect: Option<&RECT>) -> Option<RECT> {
    let focused = uia.GetFocusedElement().ok()?;
    let text_pat: IUIAutomationTextPattern2 = focused.GetCurrentPatternAs(UIA_TextPattern2Id).ok()?;
    let mut is_active = BOOL::from(false);
    let caret_range = text_pat.GetCaretRange(&mut is_active).ok()?;
    let sa = caret_range.GetBoundingRectangles().ok()?;
    read_and_destroy_bounding_rect_safearray(sa, src_rect).0
}

unsafe fn compute_popup_origin_with_caret(
    source_hwnd: HWND,
    src_opt: Option<&RECT>,
    caret_rc: Option<RECT>,
    popup_w: i32,
    popup_h: i32,
    dpi: i32,
) -> (i32, i32) {
    let work = monitor_work_area_for(source_hwnd, caret_rc);
    let margin = scale_px(12, dpi);
    let offset = scale_px(10, dpi);

    let (mut x, mut y) = if let Some(caret) = caret_rc {
        let px = caret.left;
        let py_below = caret.bottom + offset;
        let py = if py_below + popup_h <= work.bottom - margin {
            py_below
        } else {
            caret.top - popup_h - offset
        };
        (px, py)
    } else if let Some(sr) = src_opt {
        let cx = sr.left + ((sr.right - sr.left) - popup_w) / 2;
        let py = sr.bottom - popup_h - scale_px(26, dpi);
        (cx, py)
    } else {
        (work.right - popup_w - scale_px(20, dpi), work.bottom - popup_h - scale_px(20, dpi))
    };

    let max_x = (work.right - margin - popup_w).max(work.left + margin);
    let max_y = (work.bottom - margin - popup_h).max(work.top + margin);
    x = x.clamp(work.left + margin, max_x);
    y = y.clamp(work.top + margin, max_y);
    (x, y)
}

unsafe fn resolve_caret_rect(
    source_hwnd: HWND,
    uia_worker: &UiaCaretWorker,
) -> (Option<RECT>, Option<RECT>) {
    let mut src_rc = RECT::default();
    let has_src_rc = !source_hwnd.0.is_null() && GetWindowRect(source_hwnd, &mut src_rc).is_ok();
    let src_opt = has_src_rc.then_some(src_rc);
    let caret_rc = find_caret_via_gui(source_hwnd, src_opt.as_ref())
        .or_else(|| uia_worker.query_caret(src_opt, UIA_CARET_TIMEOUT));
    (src_opt, caret_rc)
}

unsafe fn set_raw_input_enabled(hwnd: HWND, enabled: bool, active_flag: &mut bool) {
    if *active_flag == enabled {
        return;
    }
    let flags = if enabled { RIDEV_INPUTSINK } else { RIDEV_REMOVE };
    let target = if enabled { hwnd } else { HWND::default() };
    let devices = [
        RAWINPUTDEVICE {
            usUsagePage: 0x01,
            usUsage: 0x06,
            dwFlags: flags,
            hwndTarget: target,
        },
        RAWINPUTDEVICE {
            usUsagePage: 0x01,
            usUsage: 0x02,
            dwFlags: flags,
            hwndTarget: target,
        },
    ];
    if RegisterRawInputDevices(&devices, size_of::<RAWINPUTDEVICE>() as u32).is_ok() {
        *active_flag = enabled;
    } else if !enabled {
        *active_flag = false;
    }
}

unsafe fn hide_popup_cell(hwnd: HWND, state_cell: &RefCell<PopupState>) {
    let should_hide_window = {
        let Ok(mut state) = state_cell.try_borrow_mut() else {
            return;
        };
        if state.timer_active {
            let _ = KillTimer(hwnd, TIMER_ID);
            state.timer_active = false;
        }
        if state.esc_hotkey_active {
            let _ = UnregisterHotKey(hwnd, ESC_HOTKEY_ID);
            state.esc_hotkey_active = false;
        }
        set_raw_input_enabled(hwnd, false, &mut state.raw_input_active);
        let was_visible = state.visible;
        state.visible = false;
        state.is_notice = false;
        state.notice_tone = PopupNoticeTone::Success;
        state.notice_title = String::new();
        state.notice_body = String::new();
        state.original_text = String::new();
        state.diff = CompactDiff {
            pages: Vec::new(),
            change_count: 0,
            duration_ms: 0,
        };
        state.placed_runs = Vec::new();
        state.page_index = 0;
        state.remaining_ms = None;
        state.copied_until = None;
        state.last_wheel_flip = None;
        state.last_raw_wheel_at = None;
        state.wheel_accum = 0;
        was_visible
    };
    if should_hide_window {
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
}

unsafe fn show_popup_cell(hwnd: HWND, state_cell: &RefCell<PopupState>, req: ShowRequest) {
    let source_hwnd = if req.source_hwnd != 0 {
        HWND(req.source_hwnd as *mut c_void)
    } else {
        GetForegroundWindow()
    };
    let uia_worker = {
        let Ok(state) = state_cell.try_borrow() else {
            return;
        };
        Arc::clone(&state.uia_worker)
    };
    let (src_opt, caret_rc) = resolve_caret_rect(source_hwnd, &uia_worker);

    let (x, y, w, h) = {
        let Ok(mut state) = state_cell.try_borrow_mut() else {
            return;
        };
        match req.content {
            PopupContent::Diff { original, diff } => {
                state.is_notice = false;
                state.notice_tone = PopupNoticeTone::Success;
                state.notice_title.clear();
                state.notice_body.clear();
                state.original_text = original;
                state.diff = diff;
            }
            PopupContent::Notice {
                tone,
                title,
                message,
            } => {
                state.is_notice = true;
                state.notice_tone = tone;
                state.notice_title = title;
                state.notice_body = message;
                state.original_text.clear();
                state.diff = CompactDiff {
                    pages: Vec::new(),
                    change_count: 0,
                    duration_ms: 0,
                };
            }
        }
        state.page_index = 0;
        state.dark_mode = req.dark_mode;
        state.source_hwnd = source_hwnd;
        state.remaining_ms = req.auto_dismiss_ms;
        state.was_hovered = false;
        state.copied_until = None;
        state.last_wheel_flip = None;
        state.last_raw_wheel_at = None;
        state.wheel_accum = 0;

        compute_popup_layout(hwnd, &mut state);
        let (w, h) = state.popup_size;
        let (x, y) = compute_popup_origin_with_caret(
            state.source_hwnd,
            src_opt.as_ref(),
            caret_rc,
            w,
            h,
            state.dpi,
        );

        if state.esc_hotkey_active {
            let _ = UnregisterHotKey(hwnd, ESC_HOTKEY_ID);
            state.esc_hotkey_active = false;
        }
        if RegisterHotKey(hwnd, ESC_HOTKEY_ID, MOD_NOREPEAT, VK_ESCAPE.0 as u32).is_ok() {
            state.esc_hotkey_active = true;
        }
        set_raw_input_enabled(hwnd, true, &mut state.raw_input_active);

        if !state.timer_active && SetTimer(hwnd, TIMER_ID, 60, None) != 0 {
            state.timer_active = true;
        }
        state.shown_at = Instant::now();
        state.last_tick = state.shown_at;
        state.visible = true;
        (x, y, w, h)
    };

    let _ = SetWindowPos(
        hwnd,
        HWND(-1isize as *mut c_void), // HWND_TOPMOST
        x,
        y,
        w,
        h,
        SWP_NOACTIVATE | SWP_SHOWWINDOW,
    );
    let _ = InvalidateRect(hwnd, None, false);
    let _ = UpdateWindow(hwnd);
}

fn is_pure_modifier_vk(vkey: u16) -> bool {
    let vk = VIRTUAL_KEY(vkey);
    matches!(
        vk,
        VK_SHIFT
            | VK_CONTROL
            | VK_MENU
            | VK_LWIN
            | VK_RWIN
            | VK_LSHIFT
            | VK_RSHIFT
            | VK_LCONTROL
            | VK_RCONTROL
            | VK_LMENU
            | VK_RMENU
    )
}

unsafe fn paint_popup(hwnd: HWND, state: &PopupState) {
    let mut ps = PAINTSTRUCT::default();
    let hdc = BeginPaint(hwnd, &mut ps);
    let mut client = RECT::default();
    let _ = GetClientRect(hwnd, &mut client);
    let cw = (client.right - client.left).max(1);
    let ch = (client.bottom - client.top).max(1);

    let mem_dc = CreateCompatibleDC(hdc);
    let bmp = CreateCompatibleBitmap(hdc, cw, ch);
    let old_bmp = SelectObject(mem_dc, HGDIOBJ(bmp.0));

    let pal = PopupPalette::for_mode(state.dark_mode);
    let bg_brush = CreateSolidBrush(pal.bg);
    FillRect(mem_dc, &client, bg_brush);
    let _ = DeleteObject(HGDIOBJ(bg_brush.0));

    let border_pen = CreatePen(PS_SOLID, 1, pal.border);
    let hollow_brush: HBRUSH = HBRUSH(null_mut());
    let old_pen = SelectObject(mem_dc, HGDIOBJ(border_pen.0));
    let null_brush = windows::Win32::Graphics::Gdi::GetStockObject(windows::Win32::Graphics::Gdi::NULL_BRUSH);
    let old_brush = SelectObject(mem_dc, null_brush);
    let _ = windows::Win32::Graphics::Gdi::Rectangle(mem_dc, 0, 0, cw, ch);
    SelectObject(mem_dc, old_brush);
    SelectObject(mem_dc, old_pen);
    let _ = DeleteObject(HGDIOBJ(border_pen.0));
    let _ = hollow_brush;

    let _ = SetBkMode(mem_dc, TRANSPARENT);
    let dpi = state.dpi.max(96);
    let pad_x = scale_px(14, dpi);
    let pad_top = scale_px(11, dpi);

    // Status dot
    let dot_d = scale_px(8, dpi);
    let dot_y = pad_top + scale_px(8, dpi);
    let dot_color = if state.is_notice && state.notice_tone == PopupNoticeTone::Warning {
        pal.dot_warning
    } else {
        pal.dot_ready
    };
    let dot_brush = CreateSolidBrush(dot_color);
    let dot_pen = CreatePen(PS_SOLID, 1, dot_color);
    let op = SelectObject(mem_dc, HGDIOBJ(dot_pen.0));
    let ob = SelectObject(mem_dc, HGDIOBJ(dot_brush.0));
    let _ = windows::Win32::Graphics::Gdi::Ellipse(mem_dc, pad_x, dot_y, pad_x + dot_d, dot_y + dot_d);
    SelectObject(mem_dc, ob);
    SelectObject(mem_dc, op);
    let _ = DeleteObject(HGDIOBJ(dot_brush.0));
    let _ = DeleteObject(HGDIOBJ(dot_pen.0));

    let font_hdr = make_ui_font(scale_px(12, dpi), true, false);
    let font_hdr_muted = make_ui_font(scale_px(11, dpi), false, false);
    let font_body = make_ui_font(scale_px(13, dpi), false, false);
    let font_bold = make_ui_font(scale_px(13, dpi), true, false);
    let font_strike = make_ui_font(scale_px(13, dpi), false, true);

    let total_pages = if state.is_notice {
        1
    } else {
        state.diff.pages.len().max(1)
    };
    let left_edge_limit = if state.is_notice {
        state.close_btn_rect.left - scale_px(6, dpi)
    } else if total_pages > 1 {
        state.prev_btn_rect.left - scale_px(6, dpi)
    } else {
        state.copy_btn_rect.left - scale_px(6, dpi)
    };
    let title_lbl = if state.is_notice {
        state.notice_title.clone()
    } else if state.diff.change_count == 1 {
        "1 fix".to_string()
    } else {
        format!("{} fixes", state.diff.change_count)
    };
    let mut count_rc = RECT {
        left: pad_x + dot_d + scale_px(7, dpi),
        top: pad_top,
        right: left_edge_limit,
        bottom: pad_top + scale_px(24, dpi),
    };
    let old_font = SelectObject(mem_dc, HGDIOBJ(font_hdr.0));
    SetTextColor(mem_dc, pal.text_primary);
    let mut w_count = wide_slice(&title_lbl);
    let _ = DrawTextW(
        mem_dc,
        &mut w_count,
        &mut count_rc,
        DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
    );
    let (cw_count, _) = measure_text(mem_dc, font_hdr, &title_lbl);

    if !state.is_notice {
        let mut hint_rc = RECT {
            left: count_rc.left + cw_count + scale_px(8, dpi),
            top: pad_top,
            right: left_edge_limit,
            bottom: pad_top + scale_px(24, dpi),
        };
        if hint_rc.right > hint_rc.left + scale_px(30, dpi) {
            SelectObject(mem_dc, HGDIOBJ(font_hdr_muted.0));
            SetTextColor(mem_dc, pal.text_muted);
            let mut w_hint = wide_slice("· Ctrl+Z to undo");
            let _ = DrawTextW(
                mem_dc,
                &mut w_hint,
                &mut hint_rc,
                DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
            );
        }
    }

    // Buttons: Optional Pager (‹ 1/N ›) + Copy original + Expand (↗) + Close (×)
    let btn_brush = CreateSolidBrush(pal.btn_bg);
    let btn_pen = CreatePen(PS_SOLID, 1, pal.btn_border);
    let op2 = SelectObject(mem_dc, HGDIOBJ(btn_pen.0));
    let ob2 = SelectObject(mem_dc, HGDIOBJ(btn_brush.0));
    let rad = scale_px(6, dpi);
    if !state.is_notice && total_pages > 1 {
        let _ = RoundRect(
            mem_dc,
            state.prev_btn_rect.left,
            state.prev_btn_rect.top,
            state.prev_btn_rect.right,
            state.prev_btn_rect.bottom,
            rad,
            rad,
        );
        let _ = RoundRect(
            mem_dc,
            state.next_btn_rect.left,
            state.next_btn_rect.top,
            state.next_btn_rect.right,
            state.next_btn_rect.bottom,
            rad,
            rad,
        );
    }
    if !state.is_notice {
        let _ = RoundRect(
            mem_dc,
            state.copy_btn_rect.left,
            state.copy_btn_rect.top,
            state.copy_btn_rect.right,
            state.copy_btn_rect.bottom,
            rad,
            rad,
        );
        let _ = RoundRect(
            mem_dc,
            state.expand_btn_rect.left,
            state.expand_btn_rect.top,
            state.expand_btn_rect.right,
            state.expand_btn_rect.bottom,
            rad,
            rad,
        );
    }
    let _ = RoundRect(
        mem_dc,
        state.close_btn_rect.left,
        state.close_btn_rect.top,
        state.close_btn_rect.right,
        state.close_btn_rect.bottom,
        rad,
        rad,
    );
    SelectObject(mem_dc, ob2);
    SelectObject(mem_dc, op2);
    let _ = DeleteObject(HGDIOBJ(btn_brush.0));
    let _ = DeleteObject(HGDIOBJ(btn_pen.0));

    SelectObject(mem_dc, HGDIOBJ(font_hdr.0));
    if !state.is_notice && total_pages > 1 {
        SetTextColor(
            mem_dc,
            if state.page_index > 0 {
                pal.text_primary
            } else {
                pal.text_muted
            },
        );
        let mut w_prev = wide_slice("‹");
        let mut prc = state.prev_btn_rect;
        let _ = DrawTextW(
            mem_dc,
            &mut w_prev,
            &mut prc,
            DT_SINGLELINE | DT_CENTER | DT_VCENTER | DT_NOPREFIX,
        );

        SetTextColor(mem_dc, pal.text_muted);
        let page_lbl = format!("{}/{}", state.page_index + 1, total_pages);
        let mut w_pl = wide_slice(&page_lbl);
        let mut plrc = state.page_label_rect;
        let _ = DrawTextW(
            mem_dc,
            &mut w_pl,
            &mut plrc,
            DT_SINGLELINE | DT_CENTER | DT_VCENTER | DT_NOPREFIX,
        );

        SetTextColor(
            mem_dc,
            if state.page_index + 1 < total_pages {
                pal.text_primary
            } else {
                pal.text_muted
            },
        );
        let mut w_next = wide_slice("›");
        let mut nrc = state.next_btn_rect;
        let _ = DrawTextW(
            mem_dc,
            &mut w_next,
            &mut nrc,
            DT_SINGLELINE | DT_CENTER | DT_VCENTER | DT_NOPREFIX,
        );
    }

    if !state.is_notice {
        SetTextColor(mem_dc, pal.text_primary);
        let copy_label = if state.copied_until.is_some() {
            "Copied!"
        } else {
            "Copy original"
        };
        let mut w_copy = wide_slice(copy_label);
        let mut cpy_rc = state.copy_btn_rect;
        let _ = DrawTextW(
            mem_dc,
            &mut w_copy,
            &mut cpy_rc,
            DT_SINGLELINE | DT_CENTER | DT_VCENTER | DT_NOPREFIX,
        );

        SetTextColor(mem_dc, pal.text_muted);
        let mut w_exp = wide_slice("↗");
        let mut exp_rc = state.expand_btn_rect;
        let _ = DrawTextW(
            mem_dc,
            &mut w_exp,
            &mut exp_rc,
            DT_SINGLELINE | DT_CENTER | DT_VCENTER | DT_NOPREFIX,
        );
    } else {
        SetTextColor(mem_dc, pal.text_muted);
    }

    let mut w_close = wide_slice("×");
    let mut cls_rc = state.close_btn_rect;
    let _ = DrawTextW(
        mem_dc,
        &mut w_close,
        &mut cls_rc,
        DT_SINGLELINE | DT_CENTER | DT_VCENTER | DT_NOPREFIX,
    );

    // Body word-diff runs
    let del_brush = CreateSolidBrush(pal.del_bg);
    let del_pen = CreatePen(PS_SOLID, 1, pal.del_bg);
    let ins_brush = CreateSolidBrush(pal.ins_bg);
    let ins_pen = CreatePen(PS_SOLID, 1, pal.ins_bg);
    let pill_rad = scale_px(4, dpi);

    for run in &state.placed_runs {
        let is_pill = matches!(run.kind, DiffSegmentKind::Delete | DiffSegmentKind::Insert)
            && run.text != " ";
        if is_pill {
            let (b, p) = if run.kind == DiffSegmentKind::Delete {
                (del_brush, del_pen)
            } else {
                (ins_brush, ins_pen)
            };
            let op_r = SelectObject(mem_dc, HGDIOBJ(p.0));
            let ob_r = SelectObject(mem_dc, HGDIOBJ(b.0));
            let _ = RoundRect(
                mem_dc,
                run.pill_rect.left,
                run.pill_rect.top,
                run.pill_rect.right,
                run.pill_rect.bottom,
                pill_rad,
                pill_rad,
            );
            SelectObject(mem_dc, ob_r);
            SelectObject(mem_dc, op_r);
        }

        let (font, color) = match run.kind {
            DiffSegmentKind::Equal => (font_body, pal.text_primary),
            DiffSegmentKind::Ellipsis => (font_body, pal.text_muted),
            DiffSegmentKind::Delete => (font_strike, pal.del_fg),
            DiffSegmentKind::Insert => (font_bold, pal.ins_fg),
        };
        SelectObject(mem_dc, HGDIOBJ(font.0));
        SetTextColor(mem_dc, color);
        let mut w_txt = wide_slice(&run.text);
        let mut txt_rc = run.rect;
        let _ = DrawTextW(
            mem_dc,
            &mut w_txt,
            &mut txt_rc,
            DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );
    }

    let _ = DeleteObject(HGDIOBJ(del_brush.0));
    let _ = DeleteObject(HGDIOBJ(del_pen.0));
    let _ = DeleteObject(HGDIOBJ(ins_brush.0));
    let _ = DeleteObject(HGDIOBJ(ins_pen.0));
    SelectObject(mem_dc, old_font);
    let _ = DeleteObject(HGDIOBJ(font_hdr.0));
    let _ = DeleteObject(HGDIOBJ(font_hdr_muted.0));
    let _ = DeleteObject(HGDIOBJ(font_body.0));
    let _ = DeleteObject(HGDIOBJ(font_bold.0));
    let _ = DeleteObject(HGDIOBJ(font_strike.0));

    let _ = BitBlt(hdc, 0, 0, cw, ch, mem_dc, 0, 0, SRCCOPY);
    SelectObject(mem_dc, old_bmp);
    let _ = DeleteObject(HGDIOBJ(bmp.0));
    let _ = DeleteDC(mem_dc);
    let _ = EndPaint(hwnd, &ps);
}

unsafe fn same_top_level_window(a: HWND, b: HWND) -> bool {
    if a == b {
        return true;
    }
    if a.0.is_null() || b.0.is_null() {
        return false;
    }
    let ra = GetAncestor(a, GA_ROOTOWNER);
    let rb = GetAncestor(b, GA_ROOTOWNER);
    !ra.0.is_null() && ra == rb
}

unsafe fn step_popup_page_cell(hwnd: HWND, state_cell: &RefCell<PopupState>, delta: i32) {
    let mut cur_rc = RECT::default();
    let has_cur = GetWindowRect(hwnd, &mut cur_rc).is_ok();
    let (x, y, w, h) = {
        let Ok(mut state) = state_cell.try_borrow_mut() else {
            return;
        };
        let total = state.diff.pages.len();
        if total <= 1 {
            return;
        }
        let next = if delta < 0 {
            state.page_index.saturating_sub(1)
        } else {
            (state.page_index + 1).min(total - 1)
        };
        if next == state.page_index {
            return;
        }

        state.page_index = next;
        if let Some(rem) = state.remaining_ms {
            state.remaining_ms = Some(rem.max(3000));
        }

        compute_popup_layout(hwnd, &mut state);
        let (w, h) = state.popup_size;
        let work = monitor_work_area_for(state.source_hwnd, has_cur.then_some(cur_rc));
        let margin = scale_px(12, state.dpi);
        let (mut x, mut y) = if has_cur {
            (cur_rc.left, cur_rc.top)
        } else {
            compute_popup_origin_with_caret(state.source_hwnd, None, None, w, h, state.dpi)
        };
        let max_x = (work.right - margin - w).max(work.left + margin);
        let max_y = (work.bottom - margin - h).max(work.top + margin);
        x = x.clamp(work.left + margin, max_x);
        y = y.clamp(work.top + margin, max_y);
        (x, y, w, h)
    };

    let _ = SetWindowPos(
        hwnd,
        HWND(-1isize as *mut c_void), // HWND_TOPMOST
        x,
        y,
        w,
        h,
        SWP_NOACTIVATE,
    );
    let _ = InvalidateRect(hwnd, None, false);
    let _ = UpdateWindow(hwnd);
}

unsafe fn dispatch_popup_msg(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    state_ptr: *const RefCell<PopupState>,
) -> LRESULT {
    match msg {
        WM_CREATE => LRESULT(0),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_ERASEBKGND => LRESULT(1),
        WM_SETCURSOR => {
            if !state_ptr.is_null() {
                if let Ok(state) = (*state_ptr).try_borrow() {
                    let mut pt = POINT::default();
                    let mut client = RECT::default();
                    if GetCursorPos(&mut pt).is_ok() && GetWindowRect(hwnd, &mut client).is_ok() {
                        let rel = POINT {
                            x: pt.x - client.left,
                            y: pt.y - client.top,
                        };
                        let total_pages = state.diff.pages.len();
                        let on_prev = !state.is_notice
                            && total_pages > 1
                            && state.page_index > 0
                            && PtInRect(&state.prev_btn_rect, rel).as_bool();
                        let on_next = !state.is_notice
                            && total_pages > 1
                            && state.page_index + 1 < total_pages
                            && PtInRect(&state.next_btn_rect, rel).as_bool();
                        let on_diff_btn = !state.is_notice
                            && (PtInRect(&state.copy_btn_rect, rel).as_bool()
                                || PtInRect(&state.expand_btn_rect, rel).as_bool());
                        let on_btn = PtInRect(&state.close_btn_rect, rel).as_bool()
                            || on_diff_btn
                            || on_prev
                            || on_next;
                        drop(state);
                        if let Ok(cur) = LoadCursorW(None, if on_btn { IDC_HAND } else { IDC_ARROW }) {
                            SetCursor(cur);
                            return LRESULT(1);
                        }
                    }
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_PAINT => {
            if !state_ptr.is_null() {
                if let Ok(state) = (*state_ptr).try_borrow() {
                    paint_popup(hwnd, &state);
                    return LRESULT(0);
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_APP_SHOW => {
            if !state_ptr.is_null() {
                let state_cell = &*state_ptr;
                let req = state_cell
                    .try_borrow()
                    .ok()
                    .and_then(|state| lock_unpoisoned(&state.pending_show).take());
                if let Some(req) = req {
                    show_popup_cell(hwnd, state_cell, req);
                }
            }
            LRESULT(0)
        }
        WM_APP_DISMISS => {
            if !state_ptr.is_null() {
                hide_popup_cell(hwnd, &*state_ptr);
            }
            LRESULT(0)
        }
        WM_HOTKEY => {
            if wparam.0 as i32 == ESC_HOTKEY_ID && !state_ptr.is_null() {
                hide_popup_cell(hwnd, &*state_ptr);
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_LBUTTONUP => {
            if !state_ptr.is_null() {
                let state_cell = &*state_ptr;
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                let pt = POINT { x, y };

                enum ClickAction {
                    None,
                    Close,
                    Expand(Arc<dyn Fn() + Send + Sync>),
                    CopyOriginal(String),
                    PageStep(i32),
                }

                let action = {
                    let Ok(mut state) = state_cell.try_borrow_mut() else {
                        return LRESULT(0);
                    };
                    if PtInRect(&state.close_btn_rect, pt).as_bool() {
                        ClickAction::Close
                    } else if !state.is_notice && PtInRect(&state.expand_btn_rect, pt).as_bool() {
                        ClickAction::Expand(Arc::clone(&state.on_expand))
                    } else if !state.is_notice && PtInRect(&state.copy_btn_rect, pt).as_bool() {
                        state.copied_until = Some(Instant::now() + Duration::from_millis(700));
                        ClickAction::CopyOriginal(state.original_text.clone())
                    } else if !state.is_notice
                        && state.diff.pages.len() > 1
                        && PtInRect(&state.prev_btn_rect, pt).as_bool()
                    {
                        ClickAction::PageStep(-1)
                    } else if !state.is_notice
                        && state.diff.pages.len() > 1
                        && PtInRect(&state.next_btn_rect, pt).as_bool()
                    {
                        ClickAction::PageStep(1)
                    } else {
                        ClickAction::None
                    }
                };

                match action {
                    ClickAction::None => {}
                    ClickAction::Close => {
                        hide_popup_cell(hwnd, state_cell);
                    }
                    ClickAction::Expand(cb) => {
                        hide_popup_cell(hwnd, state_cell);
                        cb();
                    }
                    ClickAction::CopyOriginal(orig) => {
                        let _ = crate::hotkey::write_clipboard_text(&orig);
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                    ClickAction::PageStep(delta) => {
                        step_popup_page_cell(hwnd, state_cell, delta);
                    }
                }
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            if !state_ptr.is_null() {
                let state_cell = &*state_ptr;
                let (handled, wheel_step) = {
                    let Ok(mut state) = state_cell.try_borrow_mut() else {
                        return DefWindowProcW(hwnd, msg, wparam, lparam);
                    };
                    if state.visible && !state.is_notice && state.diff.pages.len() > 1 {
                        let now = Instant::now();
                        let from_raw = state
                            .last_raw_wheel_at
                            .is_some_and(|t| now.saturating_duration_since(t) < RAW_WHEEL_DEDUP_WINDOW);
                        if from_raw {
                            (true, None)
                        } else {
                            let delta = ((wparam.0 >> 16) as u16) as i16;
                            let s = &mut *state;
                            let step = consume_wheel_delta(
                                &mut s.wheel_accum,
                                &mut s.last_wheel_flip,
                                delta,
                                now,
                            );
                            (true, step)
                        }
                    } else {
                        (false, None)
                    }
                };
                if handled {
                    if let Some(step) = wheel_step {
                        step_popup_page_cell(hwnd, state_cell, step);
                    }
                    return LRESULT(0);
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_MOUSEMOVE => LRESULT(0),
        WM_TIMER => {
            if wparam.0 == TIMER_ID && !state_ptr.is_null() {
                let state_cell = &*state_ptr;
                let should_hide = {
                    let Ok(mut state) = state_cell.try_borrow_mut() else {
                        return LRESULT(0);
                    };
                    if !state.visible {
                        false
                    } else {
                        let now = Instant::now();
                        let dt_ms = now.saturating_duration_since(state.last_tick).as_millis() as u64;
                        state.last_tick = now;

                        if let Some(until) = state.copied_until {
                            now >= until
                        } else {
                            let fg = GetForegroundWindow();
                            let fg_changed = !state.source_hwnd.0.is_null()
                                && !fg.0.is_null()
                                && fg != hwnd
                                && !same_top_level_window(fg, state.source_hwnd);
                            if fg_changed {
                                true
                            } else if let Some(rem) = state.remaining_ms {
                                let mut pt = POINT::default();
                                let mut rc = RECT::default();
                                let hovered = GetCursorPos(&mut pt).is_ok()
                                    && GetWindowRect(hwnd, &mut rc).is_ok()
                                    && PtInRect(&rc, pt).as_bool();

                                if hovered {
                                    state.was_hovered = true;
                                    false
                                } else {
                                    let mut next_rem = rem;
                                    if state.was_hovered {
                                        state.was_hovered = false;
                                        next_rem = next_rem.max(1200);
                                    }
                                    next_rem = next_rem.saturating_sub(dt_ms);
                                    state.remaining_ms = Some(next_rem);
                                    next_rem == 0
                                }
                            } else {
                                false
                            }
                        }
                    }
                };
                if should_hide {
                    hide_popup_cell(hwnd, state_cell);
                }
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_INPUT => {
            if !state_ptr.is_null() {
                let state_cell = &*state_ptr;
                enum InputAction {
                    None,
                    Hide,
                    PageStep(i32),
                }
                let action = {
                    let Ok(mut state) = state_cell.try_borrow_mut() else {
                        return DefWindowProcW(hwnd, msg, wparam, lparam);
                    };
                    let mut next_action = InputAction::None;
                    if state.visible {
                        let mut size = size_of::<RAWINPUT>() as u32;
                        let mut raw = RAWINPUT::default();
                        let copied = GetRawInputData(
                            HRAWINPUT(lparam.0 as *mut c_void),
                            RID_INPUT,
                            Some((&mut raw as *mut RAWINPUT).cast::<c_void>()),
                            &mut size,
                            size_of::<RAWINPUTHEADER>() as u32,
                        );
                        if copied != u32::MAX {
                            if raw.header.dwType == RIM_TYPEKEYBOARD.0 {
                                let kb = raw.data.keyboard;
                                const RI_KEY_BREAK_FLAG: u32 = 0x0001;
                                let is_keydown = (kb.Flags as u32 & RI_KEY_BREAK_FLAG) == 0;
                                if is_keydown
                                    && !is_pure_modifier_vk(kb.VKey)
                                    && state.shown_at.elapsed() >= Duration::from_millis(400)
                                {
                                    next_action = InputAction::Hide;
                                }
                            } else if raw.header.dwType == RIM_TYPEMOUSE.0 {
                                let btn_flags = raw.data.mouse.Anonymous.Anonymous.usButtonFlags as u32;
                                const RI_MOUSE_WHEEL_FLAG: u32 = 0x0400;
                                let click_down = (btn_flags
                                    & (RI_MOUSE_LEFT_BUTTON_DOWN
                                        | RI_MOUSE_RIGHT_BUTTON_DOWN
                                        | RI_MOUSE_MIDDLE_BUTTON_DOWN))
                                    != 0;
                                if click_down {
                                    let mut pt = POINT::default();
                                    let mut rc = RECT::default();
                                    if GetCursorPos(&mut pt).is_ok()
                                        && GetWindowRect(hwnd, &mut rc).is_ok()
                                        && !PtInRect(&rc, pt).as_bool()
                                    {
                                        next_action = InputAction::Hide;
                                    }
                                } else if (btn_flags & RI_MOUSE_WHEEL_FLAG) != 0
                                    && !state.is_notice
                                    && state.diff.pages.len() > 1
                                {
                                    let mut pt = POINT::default();
                                    let mut rc = RECT::default();
                                    if GetCursorPos(&mut pt).is_ok()
                                        && GetWindowRect(hwnd, &mut rc).is_ok()
                                        && PtInRect(&rc, pt).as_bool()
                                    {
                                        let delta =
                                            raw.data.mouse.Anonymous.Anonymous.usButtonData as i16;
                                        if delta != 0 {
                                            let now = Instant::now();
                                            let s = &mut *state;
                                            s.last_raw_wheel_at = Some(now);
                                            if let Some(step) = consume_wheel_delta(
                                                &mut s.wheel_accum,
                                                &mut s.last_wheel_flip,
                                                delta,
                                                now,
                                            ) {
                                                next_action = InputAction::PageStep(step);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    next_action
                };
                match action {
                    InputAction::None => {}
                    InputAction::Hide => hide_popup_cell(hwnd, state_cell),
                    InputAction::PageStep(step) => step_popup_page_cell(hwnd, state_cell, step),
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_CLOSE => {
            // External WM_CLOSE (e.g. Alt+F4 if somehow focused) hides rather than killing the popup thread.
            if !state_ptr.is_null() {
                hide_popup_cell(hwnd, &*state_ptr);
            }
            LRESULT(0)
        }
        WM_APP_SHUTDOWN => {
            if !state_ptr.is_null() {
                hide_popup_cell(hwnd, &*state_ptr);
            }
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            if !state_ptr.is_null() {
                let ptr = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) as *mut RefCell<PopupState>;
                if !ptr.is_null() {
                    let boxed = Box::from_raw(ptr);
                    hide_popup_cell(hwnd, &boxed);
                }
            }
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe extern "system" fn popup_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let state_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<PopupState>;
    catch_unwind(AssertUnwindSafe(|| {
        dispatch_popup_msg(hwnd, msg, wparam, lparam, state_ptr)
    }))
    .unwrap_or_else(|_| DefWindowProcW(hwnd, msg, wparam, lparam))
}

fn popup_thread_main(
    pending_show: Arc<Mutex<Option<ShowRequest>>>,
    on_expand: Arc<dyn Fn() + Send + Sync>,
    uia_worker: Arc<UiaCaretWorker>,
    ready_tx: mpsc::Sender<isize>,
) {
    unsafe {
        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let class_name: PCWSTR = w!("LlmGrammarlyDiffPopup");

        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_DROPSHADOW | CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(popup_wnd_proc),
            hInstance: hinstance.into(),
            hIcon: HICON::default(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: class_name,
            ..Default::default()
        };
        let atom = RegisterClassExW(&wc);
        if atom == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            let _ = ready_tx.send(0);
            return;
        }

        let hwnd = match CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class_name,
            w!("LLM Grammarly Diff"),
            WS_POPUP,
            0,
            0,
            320,
            96,
            None,
            None,
            hinstance,
            None,
        ) {
            Ok(h) if !h.0.is_null() => h,
            _ => {
                let _ = ready_tx.send(0);
                return;
            }
        };

        let boxed = Box::new(RefCell::new(PopupState::new(
            pending_show,
            on_expand,
            uia_worker,
        )));
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(boxed) as isize);
        apply_rounded_corners(hwnd);

        let _ = ready_tx.send(hwnd.0 as isize);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        if IsWindow(hwnd).as_bool() {
            let _ = DestroyWindow(hwnd);
            if IsWindow(hwnd).as_bool() {
                let leftover =
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) as *mut RefCell<PopupState>;
                if !leftover.is_null() {
                    drop(Box::from_raw(leftover));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rendered_page(page: &DiffPage) -> String {
        page.segments.iter().map(|s| s.text.as_str()).collect()
    }

    fn rendered_all(diff: &CompactDiff) -> String {
        diff.pages
            .iter()
            .map(rendered_page)
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn compact_diff_single_replacement_and_missing_word_insertion() {
        let d = build_compact_diff_runs(
            "can you me the file tonite",
            "can you send me the file tonight",
        );
        assert_eq!(d.change_count, 2);
        assert_eq!(d.duration_ms, 4600);
        assert_eq!(d.pages.len(), 1);
        assert!(d.pages[0]
            .segments
            .iter()
            .any(|s| s.kind == DiffSegmentKind::Insert && s.text == "send"));
        assert!(d.pages[0]
            .segments
            .iter()
            .any(|s| s.kind == DiffSegmentKind::Delete && s.text == "tonite"));
        assert!(d.pages[0]
            .segments
            .iter()
            .any(|s| s.kind == DiffSegmentKind::Insert && s.text == "tonight"));
    }

    #[test]
    fn compact_diff_keeps_full_single_paragraph_without_truncation() {
        let orig = "one two three four five six seven teh report eight nine ten eleven twelve thirteen fourteen fifteen sixteen dog seventeen eighteen nineteen twenty twentyone";
        let fix = "one two three four five six seven the report eight nine ten eleven twelve thirteen fourteen fifteen sixteen cat seventeen eighteen nineteen twenty twentyone";
        let d = build_compact_diff_runs(orig, fix);
        assert_eq!(d.pages.len(), 1);
        let text = rendered_page(&d.pages[0]);
        assert_eq!(d.change_count, 2);
        assert!(!text.contains('…'));
        assert!(text.contains("one two three"));
        assert!(text.contains("eleven twelve"));
        assert!(text.contains("twenty twentyone"));
    }

    #[test]
    fn compact_diff_keeps_all_edits_of_long_single_paragraph_on_one_page_and_scales_duration() {
        let mut orig = Vec::new();
        let mut fix = Vec::new();
        for i in 0..40 {
            orig.push(format!("wrd{i}"));
            fix.push(format!("word{i}"));
        }
        let d = build_compact_diff_runs(&orig.join(" "), &fix.join(" "));
        assert_eq!(d.pages.len(), 1);
        let all = rendered_page(&d.pages[0]);
        assert!(!all.contains('…'));
        assert!(all.contains("word0"));
        assert!(all.contains("word39"));
        assert!(d.duration_ms <= 8000 && d.duration_ms >= 4000);
    }

    #[test]
    fn compact_diff_returns_zero_changes_for_identical_text() {
        let d = build_compact_diff_runs("No changes needed.", "No changes needed.");
        assert_eq!(d.change_count, 0);
        assert!(d.pages.is_empty());
        assert_eq!(d.duration_ms, 0);
    }

    #[test]
    fn compact_diff_does_not_double_spaces_around_deleted_whitespace() {
        let d = build_compact_diff_runs(
            "Set power pdf as  default printer",
            "Set Power PDF as the default printer",
        );
        let text = rendered_all(&d);
        assert!(!text.contains("  "), "unexpected double space in {text:?}");
        assert!(d.pages[0]
            .segments
            .iter()
            .any(|s| s.kind == DiffSegmentKind::Insert && s.text == "the"));
    }

    #[test]
    fn compact_diff_skips_pure_whitespace_only_changes() {
        let d = build_compact_diff_runs("hello  world", "hello world");
        assert_eq!(d.change_count, 0);
        assert!(d.pages.is_empty());
        assert_eq!(d.duration_ms, 0);
    }

    #[test]
    fn compact_diff_splits_three_long_paragraphs_into_separate_pages_with_edits() {
        let filler: String = (0..180)
            .map(|i| format!("token{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let p1_orig = format!("First paragraph has teh mistake and {filler}");
        let p1_fix = format!("First paragraph has the mistake and {filler}");
        let p2_same = format!("Second paragraph is completely unchanged {filler}");
        let p3_orig = format!("{filler} and third paragraph is broke.");
        let p3_fix = format!("{filler} and third paragraph is broken.");

        let orig = format!("{p1_orig}\n\n{p2_same}\n\n{p3_orig}");
        let fix = format!("{p1_fix}\n\n{p2_same}\n\n{p3_fix}");

        let (para_diffs, total_paras, total_changes) = build_paragraph_diffs(&orig, &fix);
        assert_eq!(total_paras, 3);
        assert_eq!(para_diffs.len(), 2);
        assert_eq!(para_diffs[0].0, 1);
        assert_eq!(para_diffs[1].0, 3);
        assert_eq!(total_changes, 2);

        let d = build_compact_diff_runs(&orig, &fix);
        assert_eq!(d.pages.len(), 2);
        assert!(d.pages[0]
            .segments
            .iter()
            .any(|s| s.kind == DiffSegmentKind::Insert && s.text == "the"));
        assert!(rendered_page(&d.pages[0]).contains("token179"));
        assert!(d.pages[1]
            .segments
            .iter()
            .any(|s| s.kind == DiffSegmentKind::Insert && s.text == "broken"));
        assert!(rendered_page(&d.pages[1]).contains("token0"));
    }

    #[test]
    fn compact_diff_keeps_large_single_paragraph_on_one_page_and_handles_mismatched_counts() {
        let mut orig_words = Vec::new();
        let mut fix_words = Vec::new();
        for i in 0..90 {
            orig_words.push(format!("alpha{i}"));
            fix_words.push(format!("beta{i}"));
        }
        let d_huge = build_compact_diff_runs(&orig_words.join(" "), &fix_words.join(" "));
        assert_eq!(d_huge.pages.len(), 1);
        let all_huge = rendered_page(&d_huge.pages[0]);
        assert!(all_huge.contains("beta0"));
        assert!(all_huge.contains("beta89"));

        let d_mismatch = build_compact_diff_runs(
            "Same opening line.\n\nBroken first line.\nBroken second line.\n\nSame ending line.",
            "Same opening line.\n\nFixed merged line.\n\nSame ending line.",
        );
        assert!(!d_mismatch.pages.is_empty());
        assert!(rendered_all(&d_mismatch).contains("Fixed"));
    }

    #[test]
    fn uia_caret_worker_times_out_short_circuits_while_busy_and_recovers() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let calls = Arc::new(AtomicUsize::new(0));
        let release_slow = Arc::new(AtomicBool::new(false));
        let in_slow = Arc::new(AtomicBool::new(false));
        let calls_c = Arc::clone(&calls);
        let release_c = Arc::clone(&release_slow);
        let in_slow_c = Arc::clone(&in_slow);

        let worker = UiaCaretWorker::with_runner(move |_src| {
            let n = calls_c.fetch_add(1, Ordering::SeqCst);
            if n == 1 {
                in_slow_c.store(true, Ordering::SeqCst);
                while !release_c.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(5));
                }
                in_slow_c.store(false, Ordering::SeqCst);
            }
            Some(RECT {
                left: 100 + n as i32,
                top: 200,
                right: 102 + n as i32,
                bottom: 220,
            })
        });

        // 1. Fast query succeeds.
        let r0 = worker.query_caret(None, Duration::from_millis(200));
        assert_eq!(r0.map(|r| r.left), Some(100));

        // 2. Slow query exceeds caller timeout and returns None promptly.
        let t0 = Instant::now();
        let r1 = worker.query_caret(None, Duration::from_millis(35));
        assert!(r1.is_none());
        assert!(t0.elapsed() < Duration::from_millis(250));

        // Ensure the worker is still inside the slow call.
        for _ in 0..20 {
            if in_slow.load(Ordering::SeqCst) {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }

        // 3. While busy, a new query short-circuits immediately (0ms) without queuing.
        let t1 = Instant::now();
        let r_busy = worker.query_caret(None, Duration::from_millis(200));
        assert!(r_busy.is_none());
        assert!(t1.elapsed() < Duration::from_millis(30));

        // 4. Once the stalled call finishes, subsequent queries recover and succeed.
        release_slow.store(true, Ordering::SeqCst);
        for _ in 0..40 {
            if !in_slow.load(Ordering::SeqCst) {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        // Small grace for worker to clear `busy = false` after runner returns.
        let mut recovered = None;
        for _ in 0..20 {
            if let Some(rc) = worker.query_caret(None, Duration::from_millis(200)) {
                recovered = Some(rc);
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(recovered.map(|r| r.left), Some(102));

        worker.shutdown();
    }

    #[test]
    fn rect_looks_plausible_handles_bounds_and_extremes_without_overflow() {
        let bounds = RECT {
            left: 100,
            top: 100,
            right: 900,
            bottom: 700,
        };
        assert!(rect_looks_plausible(
            &RECT {
                left: 120,
                top: 150,
                right: 122,
                bottom: 170,
            },
            Some(&bounds)
        ));
        assert!(!rect_looks_plausible(
            &RECT {
                left: 500,
                top: 900,
                right: 502,
                bottom: 920,
            },
            Some(&bounds)
        ));
        assert!(!rect_looks_plausible(
            &RECT {
                left: i32::MIN,
                top: i32::MIN,
                right: i32::MAX,
                bottom: i32::MAX,
            },
            Some(&bounds)
        ));
        assert!(!rect_looks_plausible(
            &RECT {
                left: 200,
                top: 200,
                right: 200,
                bottom: 200,
            },
            None
        ));
    }

    #[test]
    fn mouse_wheel_delta_steps_one_page_per_notch_and_debounces_duplicates() {
        let mut accum = 0i32;
        let mut last_flip = None;
        let t0 = Instant::now();

        // Single notch down (-120) advances exactly +1 page (e.g. 1 -> 2).
        assert_eq!(consume_wheel_delta(&mut accum, &mut last_flip, -120, t0), Some(1));
        assert_eq!(accum, 0);

        // Immediate duplicate message within cooldown does NOT skip to page 3.
        assert_eq!(
            consume_wheel_delta(&mut accum, &mut last_flip, -120, t0 + Duration::from_millis(5)),
            None
        );

        // Next notch after cooldown advances +1 page (2 -> 3).
        let t1 = t0 + Duration::from_millis(150);
        assert_eq!(consume_wheel_delta(&mut accum, &mut last_flip, -120, t1), Some(1));

        // High-resolution sub-detent deltas accumulate until reaching a full notch.
        let t2 = t1 + Duration::from_millis(150);
        assert_eq!(consume_wheel_delta(&mut accum, &mut last_flip, 40, t2), None);
        assert_eq!(consume_wheel_delta(&mut accum, &mut last_flip, 40, t2), None);
        // Reversing direction resets prior partial accumulation.
        assert_eq!(consume_wheel_delta(&mut accum, &mut last_flip, -60, t2), None);
        assert_eq!(accum, -60);
        assert_eq!(consume_wheel_delta(&mut accum, &mut last_flip, -60, t2), Some(1));
    }

    #[test]
    fn format_token_count_and_limit_messages_cover_all_modes() {
        assert_eq!(format_token_count(0), "0");
        assert_eq!(format_token_count(999), "999");
        assert_eq!(format_token_count(1550), "1,550");
        assert_eq!(format_token_count(1234567), "1,234,567");

        let (title, body) =
            format_token_limit_popup_message(TokenLimitKind::InputTooLong, 1840, 1550, false);
        assert_eq!(title, "Text too long (1,840 / ~1,550 tokens)");
        assert!(body.contains("highlighting a shorter section"));
        assert!(body.contains("Review Docs"));

        let (title_hl, body_hl) =
            format_token_limit_popup_message(TokenLimitKind::InputTooLong, 1840, 1550, true);
        assert_eq!(title_hl, "Text too long (1,840 / ~1,550 tokens)");
        assert!(body_hl.contains("highlighting a shorter section"));
        assert!(!body_hl.contains("pressing your hotkey"));

        let (title_trunc, body_trunc) =
            format_token_limit_popup_message(TokenLimitKind::OutputTruncated, 1200, 1550, false);
        assert_eq!(title_trunc, "Text too long (1,200 / ~1,550 tokens)");
        assert!(body_trunc.contains("hit its token limit"));
        assert!(body_trunc.contains("pressing your hotkey"));

        let (title_trunc_hl, body_trunc_hl) =
            format_token_limit_popup_message(TokenLimitKind::OutputTruncated, 1200, 1550, true);
        assert_eq!(title_trunc_hl, "Text too long (1,200 / ~1,550 tokens)");
        assert!(body_trunc_hl.contains("highlighting a shorter section"));

        let (title_zero, _) =
            format_token_limit_popup_message(TokenLimitKind::InputTooLong, 2100, 0, false);
        assert_eq!(title_zero, "Text too long (2,100 tokens)");

        let (skip_title, skip_body) = format_skipped_popup_message("model returned commentary");
        assert_eq!(skip_title, "No changes made");
        assert!(skip_body.contains("model returned commentary"));

        assert_eq!(diff_popup_header_left(1, "Ctrl+Z"), "1 fix · Ctrl+Z to undo");
        assert_eq!(
            diff_popup_header_left(4, "Ctrl+Z"),
            "4 fixes · Ctrl+Z to undo"
        );
    }

    #[test]
    fn safearray_bounding_rect_unlocks_and_destroys_null_pvdata_without_leaking() {
        use windows::Win32::System::Ole::SafeArrayCreateVector;
        use windows::Win32::System::Variant::VT_R8;

        unsafe {
            // Regression test: an empty COM SAFEARRAY with pvData == NULL succeeds on
            // SafeArrayAccessData (incrementing cLocks). Skipping SafeArrayUnaccessData caused
            // SafeArrayDestroy to fail with DISP_E_ARRAYISLOCKED and permanently leak the array.
            let sa_empty = SafeArrayCreateVector(VT_R8, 0, 0);
            assert!(!sa_empty.is_null());
            (*sa_empty).pvData = null_mut();
            let (rect_empty, destroy_empty) =
                read_and_destroy_bounding_rect_safearray(sa_empty, None);
            assert!(rect_empty.is_none());
            assert!(
                destroy_empty.is_ok(),
                "SafeArrayDestroy must succeed on null-pvData SAFEARRAY: {destroy_empty:?}"
            );

            // Valid 4-element bounding rect SAFEARRAY parses and destroys cleanly.
            let sa_valid = SafeArrayCreateVector(VT_R8, 0, 4);
            assert!(!sa_valid.is_null());
            let mut ptr: *mut c_void = null_mut();
            SafeArrayAccessData(sa_valid, &mut ptr).unwrap();
            let vals: [f64; 4] = [100.0, 200.0, 12.0, 24.0];
            std::ptr::copy_nonoverlapping(vals.as_ptr(), ptr as *mut f64, 4);
            SafeArrayUnaccessData(sa_valid).unwrap();

            let (rect_valid, destroy_valid) =
                read_and_destroy_bounding_rect_safearray(sa_valid, None);
            assert_eq!(
                rect_valid,
                Some(RECT {
                    left: 100,
                    top: 200,
                    right: 112,
                    bottom: 224,
                })
            );
            assert!(
                destroy_valid.is_ok(),
                "SafeArrayDestroy must succeed on valid SAFEARRAY: {destroy_valid:?}"
            );

            // Null pointer is handled safely.
            let (rect_null, destroy_null) =
                read_and_destroy_bounding_rect_safearray(null_mut(), None);
            assert!(rect_null.is_none());
            assert!(destroy_null.is_ok());
        }
    }

    #[test]
    fn hide_popup_cell_releases_diff_and_notice_heap_buffers() {
        let state_cell = RefCell::new(PopupState::new(
            Arc::new(Mutex::new(None)),
            Arc::new(|| {}),
            Arc::new(UiaCaretWorker::new()),
        ));
        {
            let mut st = state_cell.borrow_mut();
            st.notice_title = "Long notice title".repeat(64);
            st.notice_body = "Long notice body".repeat(128);
            st.original_text = "Original paragraph text ".repeat(256);
            st.diff = build_compact_diff_runs(
                "This is a teh sample sentence with some erors.",
                "This is a the sample sentence with some errors.",
            );
            st.placed_runs.push(PlacedRun {
                rect: RECT::default(),
                pill_rect: RECT::default(),
                text: "errors".repeat(64),
                kind: DiffSegmentKind::Insert,
            });
            assert!(st.original_text.capacity() > 0);
            assert!(st.diff.pages.capacity() > 0);
            assert!(st.placed_runs.capacity() > 0);
        }

        unsafe {
            hide_popup_cell(HWND::default(), &state_cell);
        }

        let st = state_cell.borrow();
        assert_eq!(st.notice_title.capacity(), 0);
        assert_eq!(st.notice_body.capacity(), 0);
        assert_eq!(st.original_text.capacity(), 0);
        assert_eq!(st.diff.pages.capacity(), 0);
        assert_eq!(st.placed_runs.capacity(), 0);
    }
}
