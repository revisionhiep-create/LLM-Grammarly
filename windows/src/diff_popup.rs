use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::null_mut;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::core::{w, PCSTR, PCWSTR};
use windows::Win32::Foundation::{
    FreeLibrary, GetLastError, BOOL, COLORREF, ERROR_CLASS_ALREADY_EXISTS, HWND, LPARAM, LRESULT,
    POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, ClientToScreen, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW,
    CreatePen, CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, EndPaint, FillRect,
    GetMonitorInfoW, GetTextExtentPoint32W, InvalidateRect, MonitorFromRect, MonitorFromWindow,
    PtInRect, RoundRect, SelectObject, SetBkMode, SetTextColor, CLIP_DEFAULT_PRECIS,
    CLEARTYPE_QUALITY, DEFAULT_CHARSET, DEFAULT_PITCH, DT_CENTER, DT_NOPREFIX, DT_SINGLELINE,
    DT_VCENTER, FF_SWISS, FW_NORMAL, FW_SEMIBOLD, HBRUSH, HFONT, HGDIOBJ, MONITORINFO,
    MONITOR_DEFAULTTONEAREST, PAINTSTRUCT, PS_SOLID, SRCCOPY, TRANSPARENT,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::System::Ole::{SafeArrayAccessData, SafeArrayDestroy, SafeArrayUnaccessData};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationTextPattern2, UIA_TextPattern2Id,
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
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetCursorPos,
    GetForegroundWindow, GetGUIThreadInfo, GetMessageW, GetWindowLongPtrW, GetWindowRect,
    GetWindowThreadProcessId, KillTimer, LoadCursorW, PostMessageW, PostQuitMessage,
    RegisterClassExW, SetCursor, SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    SystemParametersInfoW, TranslateMessage, CS_DROPSHADOW, CS_HREDRAW, CS_VREDRAW, GUITHREADINFO,
    GWLP_USERDATA, HICON, IDC_ARROW, IDC_HAND, MA_NOACTIVATE, MSG, RI_MOUSE_LEFT_BUTTON_DOWN,
    RI_MOUSE_MIDDLE_BUTTON_DOWN, RI_MOUSE_RIGHT_BUTTON_DOWN, SPI_GETWORKAREA, SWP_NOACTIVATE,
    SWP_SHOWWINDOW, SW_HIDE, WM_APP, WM_CLOSE, WM_CREATE, WM_DESTROY, WM_ERASEBKGND, WM_HOTKEY,
    WM_INPUT, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT,
    WM_SETCURSOR, WM_TIMER, WNDCLASSEXW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_POPUP,
};

use crate::config::DiffPopupDismiss;
use crate::doc_review::{compute_word_diff, DiffOp};

const POPUP_MAX_WIDTH_DIP: i32 = 520;
const POPUP_MIN_WIDTH_DIP: i32 = 300;

const TIMER_ID: usize = 1;
const ESC_HOTKEY_ID: i32 = 9001;
const WM_APP_SHOW: u32 = WM_APP + 60;
const WM_APP_DISMISS: u32 = WM_APP + 61;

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

pub fn build_paragraph_diffs(
    original: &str,
    fixed: &str,
) -> (Vec<(usize, Vec<DiffOp>, usize)>, usize, usize) {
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

struct ShowRequest {
    original: String,
    diff: CompactDiff,
    auto_dismiss_ms: Option<u64>,
    dark_mode: bool,
    source_hwnd: isize,
}

pub struct DiffPopupHandle {
    hwnd_raw: isize,
    pending_show: Arc<Mutex<Option<ShowRequest>>>,
    join: Option<JoinHandle<()>>,
}

impl DiffPopupHandle {
    pub fn new(on_expand: Arc<dyn Fn() + Send + Sync>) -> Self {
        let pending_show = Arc::new(Mutex::new(None));
        let pending_thread = Arc::clone(&pending_show);
        let (ready_tx, ready_rx) = mpsc::channel();

        let join = thread::Builder::new()
            .name("diff-popup".to_string())
            .spawn(move || {
                popup_thread_main(pending_thread, on_expand, ready_tx);
            })
            .ok();

        let hwnd_raw = if join.is_some() {
            ready_rx.recv_timeout(Duration::from_secs(2)).unwrap_or(0)
        } else {
            0
        };

        Self {
            hwnd_raw,
            pending_show,
            join,
        }
    }

    pub fn show(
        &self,
        original: String,
        fixed: String,
        dark_mode: bool,
        source_window: isize,
        dismiss_mode: DiffPopupDismiss,
    ) {
        if self.hwnd_raw == 0 {
            return;
        }
        let diff = build_compact_diff_runs(&original, &fixed);
        if diff.change_count == 0 || diff.pages.is_empty() {
            return;
        }
        let auto_dismiss_ms = dismiss_mode.resolve_duration_ms(diff.duration_ms);
        if let Ok(mut guard) = self.pending_show.lock() {
            *guard = Some(ShowRequest {
                original,
                diff,
                auto_dismiss_ms,
                dark_mode,
                source_hwnd: source_window,
            });
        }
        unsafe {
            let _ = PostMessageW(
                HWND(self.hwnd_raw as *mut c_void),
                WM_APP_SHOW,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }

    pub fn dismiss(&self) {
        if self.hwnd_raw == 0 {
            return;
        }
        if let Ok(mut guard) = self.pending_show.lock() {
            *guard = None;
        }
        unsafe {
            let _ = PostMessageW(
                HWND(self.hwnd_raw as *mut c_void),
                WM_APP_DISMISS,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }

    pub fn shutdown(&mut self) {
        if self.hwnd_raw != 0 {
            if let Ok(mut guard) = self.pending_show.lock() {
                *guard = None;
            }
            unsafe {
                let _ = PostMessageW(
                    HWND(self.hwnd_raw as *mut c_void),
                    WM_CLOSE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
            self.hwnd_raw = 0;
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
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
    visible: bool,
    dark_mode: bool,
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
    ) -> Self {
        let now = Instant::now();
        Self {
            pending_show,
            on_expand,
            visible: false,
            dark_mode: true,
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
            if let Some(proc) = GetProcAddress(huser, PCSTR(b"GetDpiForWindow\0".as_ptr())) {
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
            if let Some(proc) = GetProcAddress(hdwm, PCSTR(b"DwmSetWindowAttribute\0".as_ptr())) {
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

    let total_pages = state.diff.pages.len().max(1);
    if state.page_index >= total_pages {
        state.page_index = 0;
    }

    let count_lbl = if state.diff.change_count == 1 {
        "1 fix".to_string()
    } else {
        format!("{} fixes", state.diff.change_count)
    };
    let header_left = if total_pages > 1 {
        count_lbl
    } else {
        format!("{count_lbl} · Ctrl+Z to undo")
    };
    let (hdr_left_w, _) = measure_text(mem_dc, font_hdr, &header_left);
    let (copy_w, _) = measure_text(mem_dc, font_hdr, "Copy original");
    let copy_btn_w = copy_w + scale_px(14, dpi);
    let expand_btn_w = scale_px(22, dpi);
    let close_btn_w = scale_px(22, dpi);
    let btn_gap = scale_px(5, dpi);

    let nav_arrow_w = scale_px(20, dpi);
    let page_lbl = format!("{}/{}", state.page_index + 1, total_pages);
    let (page_lbl_w_raw, _) = measure_text(mem_dc, font_hdr, &page_lbl);
    let page_lbl_w = page_lbl_w_raw + scale_px(6, dpi);
    let pager_total_w = if total_pages > 1 {
        nav_arrow_w + scale_px(2, dpi) + page_lbl_w + scale_px(2, dpi) + nav_arrow_w + scale_px(8, dpi)
    } else {
        0
    };

    let min_header_w = scale_px(14, dpi)
        + hdr_left_w
        + scale_px(10, dpi)
        + pager_total_w
        + copy_btn_w
        + btn_gap
        + expand_btn_w
        + btn_gap
        + close_btn_w;

    let page_segments: &[DiffSegment] = state
        .diff
        .pages
        .get(state.page_index)
        .map(|p| p.segments.as_slice())
        .unwrap_or(&[]);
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
    let w = rc.right - rc.left;
    let h = rc.bottom - rc.top;
    if h <= 0 || h > 280 || w < 0 || w > 1200 {
        return false;
    }
    if let Some(b) = bounds {
        if rc.left < b.left - 80 || rc.right > b.right + 80 || rc.top < b.top - 80 || rc.bottom > b.bottom + 80 {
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

unsafe fn find_caret_via_uia(src_rect: Option<&RECT>) -> Option<RECT> {
    let uia: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok()?;
    let focused = uia.GetFocusedElement().ok()?;
    let text_pat: IUIAutomationTextPattern2 = focused.GetCurrentPatternAs(UIA_TextPattern2Id).ok()?;
    let mut is_active = BOOL::from(false);
    let caret_range = text_pat.GetCaretRange(&mut is_active).ok()?;
    let sa = caret_range.GetBoundingRectangles().ok()?;
    if sa.is_null() {
        return None;
    }
    let mut result = None;
    let mut data_ptr: *mut c_void = null_mut();
    if SafeArrayAccessData(sa, &mut data_ptr).is_ok() && !data_ptr.is_null() {
        let valid_shape = (*sa).cDims >= 1 && (*sa).cbElements == size_of::<f64>() as u32;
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
        let _ = SafeArrayUnaccessData(sa);
    }
    let _ = SafeArrayDestroy(sa);
    result
}

unsafe fn compute_popup_origin(source_hwnd: HWND, popup_w: i32, popup_h: i32, dpi: i32) -> (i32, i32) {
    let mut src_rc = RECT::default();
    let has_src_rc = !source_hwnd.0.is_null() && GetWindowRect(source_hwnd, &mut src_rc).is_ok();
    let src_opt = has_src_rc.then_some(&src_rc);

    let caret_rc = find_caret_via_gui(source_hwnd, src_opt).or_else(|| find_caret_via_uia(src_opt));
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

unsafe fn hide_popup(hwnd: HWND, state: &mut PopupState) {
    if state.timer_active {
        let _ = KillTimer(hwnd, TIMER_ID);
        state.timer_active = false;
    }
    if state.esc_hotkey_active {
        let _ = UnregisterHotKey(hwnd, ESC_HOTKEY_ID);
        state.esc_hotkey_active = false;
    }
    set_raw_input_enabled(hwnd, false, &mut state.raw_input_active);
    if state.visible {
        let _ = ShowWindow(hwnd, SW_HIDE);
        state.visible = false;
    }
    state.original_text.clear();
    state.page_index = 0;
    state.remaining_ms = None;
    state.copied_until = None;
    state.last_wheel_flip = None;
}

unsafe fn show_popup(hwnd: HWND, state: &mut PopupState, req: ShowRequest) {
    state.original_text = req.original;
    state.diff = req.diff;
    state.page_index = 0;
    state.dark_mode = req.dark_mode;
    state.source_hwnd = if req.source_hwnd != 0 {
        HWND(req.source_hwnd as *mut c_void)
    } else {
        GetForegroundWindow()
    };
    state.remaining_ms = req.auto_dismiss_ms;
    state.was_hovered = false;
    state.copied_until = None;
    state.last_wheel_flip = None;

    compute_popup_layout(hwnd, state);
    let (w, h) = state.popup_size;
    let (x, y) = compute_popup_origin(state.source_hwnd, w, h, state.dpi);

    if state.esc_hotkey_active {
        let _ = UnregisterHotKey(hwnd, ESC_HOTKEY_ID);
        state.esc_hotkey_active = false;
    }
    if RegisterHotKey(hwnd, ESC_HOTKEY_ID, MOD_NOREPEAT, VK_ESCAPE.0 as u32).is_ok() {
        state.esc_hotkey_active = true;
    }
    set_raw_input_enabled(hwnd, true, &mut state.raw_input_active);

    if !state.timer_active {
        if SetTimer(hwnd, TIMER_ID, 60, None) != 0 {
            state.timer_active = true;
        }
    }
    state.shown_at = Instant::now();
    state.last_tick = state.shown_at;
    state.visible = true;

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
    let dot_brush = CreateSolidBrush(pal.dot_ready);
    let dot_pen = CreatePen(PS_SOLID, 1, pal.dot_ready);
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

    let total_pages = state.diff.pages.len().max(1);
    let left_edge_limit = if total_pages > 1 {
        state.prev_btn_rect.left - scale_px(6, dpi)
    } else {
        state.copy_btn_rect.left - scale_px(6, dpi)
    };
    let count_lbl = if state.diff.change_count == 1 {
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
    let mut w_count = wide_slice(&count_lbl);
    let _ = DrawTextW(
        mem_dc,
        &mut w_count,
        &mut count_rc,
        DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
    );
    let (cw_count, _) = measure_text(mem_dc, font_hdr, &count_lbl);

    if total_pages <= 1 {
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
    if total_pages > 1 {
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
    if total_pages > 1 {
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

unsafe fn step_popup_page(hwnd: HWND, state: &mut PopupState, delta: i32) {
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

    let mut cur_rc = RECT::default();
    let has_cur = GetWindowRect(hwnd, &mut cur_rc).is_ok();
    state.page_index = next;
    if let Some(rem) = state.remaining_ms {
        state.remaining_ms = Some(rem.max(3000));
    }

    compute_popup_layout(hwnd, state);
    let (w, h) = state.popup_size;
    let work = monitor_work_area_for(state.source_hwnd, has_cur.then_some(cur_rc));
    let margin = scale_px(12, state.dpi);
    let (mut x, mut y) = if has_cur {
        (cur_rc.left, cur_rc.top)
    } else {
        compute_popup_origin(state.source_hwnd, w, h, state.dpi)
    };
    let max_x = (work.right - margin - w).max(work.left + margin);
    let max_y = (work.bottom - margin - h).max(work.top + margin);
    x = x.clamp(work.left + margin, max_x);
    y = y.clamp(work.top + margin, max_y);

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
}

unsafe extern "system" fn popup_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let state_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut PopupState;

    match msg {
        WM_CREATE => LRESULT(0),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_ERASEBKGND => LRESULT(1),
        WM_SETCURSOR => {
            if !state_ptr.is_null() {
                let state = &*state_ptr;
                let mut pt = POINT::default();
                let mut client = RECT::default();
                if GetCursorPos(&mut pt).is_ok() && GetWindowRect(hwnd, &mut client).is_ok() {
                    let rel = POINT {
                        x: pt.x - client.left,
                        y: pt.y - client.top,
                    };
                    let total_pages = state.diff.pages.len();
                    let on_prev = total_pages > 1
                        && state.page_index > 0
                        && PtInRect(&state.prev_btn_rect, rel).as_bool();
                    let on_next = total_pages > 1
                        && state.page_index + 1 < total_pages
                        && PtInRect(&state.next_btn_rect, rel).as_bool();
                    let on_btn = PtInRect(&state.copy_btn_rect, rel).as_bool()
                        || PtInRect(&state.expand_btn_rect, rel).as_bool()
                        || PtInRect(&state.close_btn_rect, rel).as_bool()
                        || on_prev
                        || on_next;
                    if let Ok(cur) = LoadCursorW(None, if on_btn { IDC_HAND } else { IDC_ARROW }) {
                        SetCursor(cur);
                        return LRESULT(1);
                    }
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_PAINT => {
            if !state_ptr.is_null() {
                paint_popup(hwnd, &*state_ptr);
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_APP_SHOW => {
            if !state_ptr.is_null() {
                let state = &mut *state_ptr;
                let req = state.pending_show.lock().ok().and_then(|mut g| g.take());
                if let Some(req) = req {
                    show_popup(hwnd, state, req);
                }
            }
            LRESULT(0)
        }
        WM_APP_DISMISS => {
            if !state_ptr.is_null() {
                hide_popup(hwnd, &mut *state_ptr);
            }
            LRESULT(0)
        }
        WM_HOTKEY => {
            if wparam.0 as i32 == ESC_HOTKEY_ID && !state_ptr.is_null() {
                hide_popup(hwnd, &mut *state_ptr);
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_LBUTTONUP => {
            if !state_ptr.is_null() {
                let state = &mut *state_ptr;
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                let pt = POINT { x, y };
                if PtInRect(&state.close_btn_rect, pt).as_bool() {
                    hide_popup(hwnd, state);
                } else if PtInRect(&state.expand_btn_rect, pt).as_bool() {
                    let cb = Arc::clone(&state.on_expand);
                    hide_popup(hwnd, state);
                    cb();
                } else if PtInRect(&state.copy_btn_rect, pt).as_bool() {
                    let _ = crate::hotkey::write_clipboard_text(&state.original_text);
                    state.copied_until = Some(Instant::now() + Duration::from_millis(700));
                    let _ = InvalidateRect(hwnd, None, false);
                } else if state.diff.pages.len() > 1 && PtInRect(&state.prev_btn_rect, pt).as_bool() {
                    step_popup_page(hwnd, state, -1);
                } else if state.diff.pages.len() > 1 && PtInRect(&state.next_btn_rect, pt).as_bool() {
                    step_popup_page(hwnd, state, 1);
                }
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            if !state_ptr.is_null() {
                let state = &mut *state_ptr;
                if state.visible && state.diff.pages.len() > 1 {
                    let delta = ((wparam.0 >> 16) as u16) as i16;
                    if delta != 0 {
                        step_popup_page(hwnd, state, if delta < 0 { 1 } else { -1 });
                        state.last_wheel_flip = Some(Instant::now());
                        return LRESULT(0);
                    }
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_MOUSEMOVE => LRESULT(0),
        WM_TIMER => {
            if wparam.0 == TIMER_ID && !state_ptr.is_null() {
                let state = &mut *state_ptr;
                if !state.visible {
                    return LRESULT(0);
                }
                let now = Instant::now();
                let dt_ms = now.saturating_duration_since(state.last_tick).as_millis() as u64;
                state.last_tick = now;

                if let Some(until) = state.copied_until {
                    if now >= until {
                        hide_popup(hwnd, state);
                    }
                    return LRESULT(0);
                }

                let fg = GetForegroundWindow();
                if !state.source_hwnd.0.is_null() && !fg.0.is_null() && fg != state.source_hwnd && fg != hwnd {
                    hide_popup(hwnd, state);
                    return LRESULT(0);
                }

                if let Some(rem) = state.remaining_ms {
                    let mut pt = POINT::default();
                    let mut rc = RECT::default();
                    let hovered = GetCursorPos(&mut pt).is_ok()
                        && GetWindowRect(hwnd, &mut rc).is_ok()
                        && PtInRect(&rc, pt).as_bool();

                    if hovered {
                        state.was_hovered = true;
                    } else {
                        let mut next_rem = rem;
                        if state.was_hovered {
                            state.was_hovered = false;
                            next_rem = next_rem.max(1200);
                        }
                        next_rem = next_rem.saturating_sub(dt_ms);
                        state.remaining_ms = Some(next_rem);
                        if next_rem == 0 {
                            hide_popup(hwnd, state);
                        }
                    }
                }
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_INPUT => {
            if !state_ptr.is_null() {
                let state = &mut *state_ptr;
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
                                hide_popup(hwnd, state);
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
                                    hide_popup(hwnd, state);
                                }
                            } else if (btn_flags & RI_MOUSE_WHEEL_FLAG) != 0
                                && state.diff.pages.len() > 1
                                && state
                                    .last_wheel_flip
                                    .is_none_or(|t| t.elapsed() >= Duration::from_millis(80))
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
                                        step_popup_page(
                                            hwnd,
                                            state,
                                            if delta < 0 { 1 } else { -1 },
                                        );
                                        state.last_wheel_flip = Some(Instant::now());
                                    }
                                }
                            }
                        }
                    }
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_CLOSE => {
            if !state_ptr.is_null() {
                hide_popup(hwnd, &mut *state_ptr);
            }
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            if !state_ptr.is_null() {
                let ptr = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) as *mut PopupState;
                if !ptr.is_null() {
                    let mut boxed = Box::from_raw(ptr);
                    hide_popup(hwnd, &mut boxed);
                }
            }
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn popup_thread_main(
    pending_show: Arc<Mutex<Option<ShowRequest>>>,
    on_expand: Arc<dyn Fn() + Send + Sync>,
    ready_tx: mpsc::Sender<isize>,
) {
    unsafe {
        let com_ok = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        let _com_guard = com_ok.then_some(ComGuard);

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

        let boxed = Box::new(PopupState::new(pending_show, on_expand));
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(boxed) as isize);
        apply_rounded_corners(hwnd);

        let _ = ready_tx.send(hwnd.0 as isize);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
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
}
