use eframe::egui;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::collections::VecDeque;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::backup::{
    check_file_not_locked, probe_dir_writable, resolve_backup_dir, ResolvedBackupDir,
};
use crate::config::{
    default_backup_dir, default_model_dir, delete_cached_model_file, display_model_name,
    effective_model_dir, format_idle_unload_label, ignore_word_collides, is_local_model_url,
    list_cached_models, load_config, local_file_url, local_model_path,
    model_path_supports_rewrite_clarity, model_path_supports_wrong_word_fix,
    normalize_ignore_words, normalize_model_url, partial_download_path, preset_for_filename,
    preset_for_url, save_config, supports_rewrite_clarity, supports_wrong_word_fix, AppConfig,
    CachedModelFile, ComputeMode, HotkeyBinding, IgnoreWordEntry, WindowState,
    DIFF_POPUP_DISMISS_OPTIONS, IDLE_UNLOAD_OPTIONS, MODEL_PRESETS, MODEL_TIERS,
};
use crate::controller::{
    controller_loop, AppPhase, CtrlCmd, LastFixDiff, SharedState,
};
use crate::doc_review::{
    extract_ignorable_original_words, save_document, save_document_as, spawn_review_worker,
    DiffOp, DocFormat, DocWorkerEvent, LoadedDocument, ReviewDecision, ReviewScope,
};
use crate::hotkey::HotkeyController;
use crate::icon;
use crate::icon_render;
use crate::llm::{LlmHandle, PromptMode};
use crate::taskbar::{
    get_window_placement_state, open_folder_in_explorer, pick_document_dialog, pick_folder_dialog,
    restore_window_position, save_document_dialog, set_launch_at_login, set_window_dark_titlebar,
    ShellBridge, ShellCommand, TaskbarProgress,
};
use crate::updater::{
    check_for_updates, download_update, ReleaseInfo, UpdateCheckOutcome, UpdateDownloadProgress,
};
use crate::widgets::{
    apply_theme_visuals, card_frame, chip_button, collapsible_section_header,
    draw_neutral_progress_bar, font_regular, font_semibold, format_bytes, format_eta,
    format_speed, hairline_divider, heading_with_subtitle, inline_switch_row, install_fonts,
    power_switch_row, primary_button, render_hotkey_row, secondary_button, section_overline,
    segmented_tabs, settings_gear_button, shorten_middle, status_pill, text_bold, text_regular,
    text_semibold, theme_switch, HotkeyRowAction, ThemeColors,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ActiveTab {
    #[default]
    LiveFix,
    ReviewDocs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum SettingsTab {
    #[default]
    General,
    Hotkeys,
    Models,
    IgnoreWords,
}

#[derive(Default)]
struct IgnoreWordsUiState {
    word_input: String,
    match_case: bool,
    ignore_word_boundary: bool,
    search_filter: String,
    notice: Option<(String, bool)>,
    confirm_clear_all: bool,
}

#[derive(Debug, Clone)]
enum PendingDocAction {
    CloseDoc,
    LoadDoc(PathBuf),
    QuitApp,
}

#[derive(Debug, Clone)]
enum UpdatePhase {
    Idle,
    Checking,
    UpToDate {
        checked_version: String,
    },
    Available(ReleaseInfo),
    Downloading {
        info: ReleaseInfo,
        downloaded: u64,
        total: Option<u64>,
        speed_bps: f64,
    },
    Downloaded {
        info: ReleaseInfo,
        path: PathBuf,
    },
    Error {
        message: String,
        retry_info: Option<ReleaseInfo>,
    },
}

enum UpdateEvent {
    CheckDone(anyhow::Result<UpdateCheckOutcome>),
    DownloadProgress(UpdateDownloadProgress),
    DownloadDone(anyhow::Result<PathBuf>),
}

struct UpdateUiState {
    phase: UpdatePhase,
    rx: Option<Receiver<UpdateEvent>>,
    cancel: Option<Arc<AtomicBool>>,
}

impl Default for UpdateUiState {
    fn default() -> Self {
        Self {
            phase: UpdatePhase::Idle,
            rx: None,
            cancel: None,
        }
    }
}

struct DocReviewUiState {
    doc: Option<LoadedDocument>,
    doc_generation: u64,
    prompt_mode: PromptMode,
    active_run_prompt_mode: PromptMode,
    scope: ReviewScope,
    current_batch: usize,
    side_by_side: bool,
    show_changed_only: bool,
    editing_item: Option<(usize, String)>,
    pending_discard_action: Option<PendingDocAction>,
    confirmed_quit: bool,
    running: bool,
    cancel: Option<Arc<AtomicBool>>,
    progress_batch: usize,
    progress_total_batches: usize,
    progress_done: usize,
    progress_total: usize,
    worker_rx: Option<Receiver<DocWorkerEvent>>,
    worker_join: Option<JoinHandle<()>>,
    pending_start_after_load: Option<ReviewScope>,
    pending_load_seen_busy: bool,
    error: Option<String>,
    notice: Option<String>,
    backup_open: bool,
    backup_dir_input: String,
    resolved_backup: ResolvedBackupDir,
    picking_doc: Arc<AtomicBool>,
    picking_backup_dir: Arc<AtomicBool>,
    saving_as: Arc<AtomicBool>,
    picked_doc_slot: Arc<Mutex<Option<PathBuf>>>,
    picked_backup_slot: Arc<Mutex<Option<PathBuf>>>,
    save_as_slot: Arc<Mutex<Option<(u64, PathBuf)>>>,
}

impl DocReviewUiState {
    fn new(cfg: &AppConfig) -> Self {
        let resolved_backup = resolve_backup_dir(cfg.backup_dir.as_deref());
        let backup_dir_input = resolved_backup.path.to_string_lossy().into_owned();
        Self {
            doc: None,
            doc_generation: 0,
            prompt_mode: PromptMode::GrammarOnly,
            active_run_prompt_mode: PromptMode::GrammarOnly,
            scope: ReviewScope::OneBatch,
            current_batch: 0,
            side_by_side: false,
            show_changed_only: false,
            editing_item: None,
            pending_discard_action: None,
            confirmed_quit: false,
            running: false,
            cancel: None,
            progress_batch: 0,
            progress_total_batches: 0,
            progress_done: 0,
            progress_total: 0,
            worker_rx: None,
            worker_join: None,
            pending_start_after_load: None,
            pending_load_seen_busy: false,
            error: None,
            notice: None,
            backup_open: false,
            backup_dir_input,
            resolved_backup,
            picking_doc: Arc::new(AtomicBool::new(false)),
            picking_backup_dir: Arc::new(AtomicBool::new(false)),
            saving_as: Arc::new(AtomicBool::new(false)),
            picked_doc_slot: Arc::new(Mutex::new(None)),
            picked_backup_slot: Arc::new(Mutex::new(None)),
            save_as_slot: Arc::new(Mutex::new(None)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HotkeyTarget {
    Fix,
    TogglePower,
    Rewrite,
}

struct FolderPickerGuard {
    flag: Arc<AtomicBool>,
    ctx: egui::Context,
}

impl Drop for FolderPickerGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Relaxed);
        self.ctx.request_repaint();
    }
}

struct ModelFileCache {
    storage_dir: Option<PathBuf>,
    path: Option<PathBuf>,
    checked_at: Option<Instant>,
    cached_size: Option<u64>,
    part_size: Option<u64>,
    cached_models: Vec<CachedModelFile>,
    last_phase_tag: u8,
}

impl Default for ModelFileCache {
    fn default() -> Self {
        Self {
            storage_dir: None,
            path: None,
            checked_at: None,
            cached_size: None,
            part_size: None,
            cached_models: Vec::new(),
            last_phase_tag: u8::MAX,
        }
    }
}

fn phase_tag(phase: &AppPhase) -> u8 {
    match phase {
        AppPhase::Off => 0,
        AppPhase::Downloading { .. } => 1,
        AppPhase::Loading => 2,
        AppPhase::On { .. } => 3,
        AppPhase::Fixing { .. } => 4,
        AppPhase::Standby => 5,
        AppPhase::Unloading => 6,
    }
}

impl ModelFileCache {
    fn invalidate(&mut self) {
        self.last_phase_tag = u8::MAX;
    }

    fn get(
        &mut self,
        storage_dir: &PathBuf,
        preview_path: Option<&PathBuf>,
        phase: &AppPhase,
    ) -> (Option<u64>, Option<u64>) {
        let tag = phase_tag(phase);
        let dir_changed = self.storage_dir.as_ref() != Some(storage_dir);
        let path_changed = self.path.as_ref() != preview_path;
        let phase_changed = self.last_phase_tag != tag;
        let ttl_expired = self
            .checked_at
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(1));

        if dir_changed || path_changed || phase_changed || ttl_expired {
            self.storage_dir = Some(storage_dir.clone());
            self.path = preview_path.cloned();
            self.last_phase_tag = tag;
            self.checked_at = Some(Instant::now());
            self.cached_size = preview_path
                .and_then(|p| fs::metadata(p).ok())
                .map(|m| m.len());
            self.part_size = preview_path
                .map(|p| partial_download_path(p))
                .and_then(|p| fs::metadata(p).ok())
                .map(|m| m.len())
                .filter(|&sz| sz > 0);
            self.cached_models = list_cached_models(storage_dir);
        }

        (self.cached_size, self.part_size)
    }

    fn models(&self) -> &[CachedModelFile] {
        &self.cached_models
    }
}

fn egui_key_to_vk(key: egui::Key) -> Option<u32> {
    use egui::Key;
    let vk = match key {
        Key::A => 0x41,
        Key::B => 0x42,
        Key::C => 0x43,
        Key::D => 0x44,
        Key::E => 0x45,
        Key::F => 0x46,
        Key::G => 0x47,
        Key::H => 0x48,
        Key::I => 0x49,
        Key::J => 0x4A,
        Key::K => 0x4B,
        Key::L => 0x4C,
        Key::M => 0x4D,
        Key::N => 0x4E,
        Key::O => 0x4F,
        Key::P => 0x50,
        Key::Q => 0x51,
        Key::R => 0x52,
        Key::S => 0x53,
        Key::T => 0x54,
        Key::U => 0x55,
        Key::V => 0x56,
        Key::W => 0x57,
        Key::X => 0x58,
        Key::Y => 0x59,
        Key::Z => 0x5A,
        Key::Num0 => 0x30,
        Key::Num1 => 0x31,
        Key::Num2 => 0x32,
        Key::Num3 => 0x33,
        Key::Num4 => 0x34,
        Key::Num5 => 0x35,
        Key::Num6 => 0x36,
        Key::Num7 => 0x37,
        Key::Num8 => 0x38,
        Key::Num9 => 0x39,
        Key::F1 => 0x70,
        Key::F2 => 0x71,
        Key::F3 => 0x72,
        Key::F4 => 0x73,
        Key::F5 => 0x74,
        Key::F6 => 0x75,
        Key::F7 => 0x76,
        Key::F8 => 0x77,
        Key::F9 => 0x78,
        Key::F10 => 0x79,
        Key::F11 => 0x7A,
        Key::F12 => 0x7B,
        Key::Space => 0x20,
        Key::Tab => 0x09,
        Key::Insert => 0x2D,
        Key::Delete => 0x2E,
        Key::Home => 0x24,
        Key::End => 0x23,
        Key::PageUp => 0x21,
        Key::PageDown => 0x22,
        Key::ArrowLeft => 0x25,
        Key::ArrowUp => 0x26,
        Key::ArrowRight => 0x27,
        Key::ArrowDown => 0x28,
        Key::Minus => 0xBD,
        Key::Equals => 0xBB,
        Key::OpenBracket => 0xDB,
        Key::CloseBracket => 0xDD,
        Key::Semicolon => 0xBA,
        Key::Quote => 0xDE,
        Key::Comma => 0xBC,
        Key::Period => 0xBE,
        Key::Slash => 0xBF,
        Key::Backtick => 0xC0,
        Key::Backslash => 0xDC,
        _ => return None,
    };
    Some(vk)
}

pub struct KeyboardLlmApp {
    config: AppConfig,
    url_input: String,
    dir_input: String,
    shared_url: Arc<Mutex<String>>,
    shared_dir: Arc<Mutex<PathBuf>>,
    shared_compute_mode: Arc<Mutex<ComputeMode>>,
    shared_hotkey: Arc<Mutex<Option<HotkeyBinding>>>,
    shared_fix_wrong_words: Arc<AtomicBool>,
    shared_model_supports_wrong_words: Arc<AtomicBool>,
    shared_model_supports_rewrite_clarity: Arc<AtomicBool>,
    shared_idle_unload_minutes: Arc<AtomicU32>,
    shared_show_notifications: Arc<AtomicBool>,
    shared_show_diff_popup: Arc<AtomicBool>,
    shared_diff_popup_dismiss: Arc<AtomicU32>,
    shared_dark_mode: Arc<AtomicBool>,
    shared_recording: Arc<AtomicBool>,
    doc_review_busy: Arc<AtomicBool>,
    llm: Arc<LlmHandle>,
    state: Arc<Mutex<SharedState>>,
    ctrl_tx: Sender<CtrlCmd>,
    ctrl_join: Option<JoinHandle<()>>,
    shell: Option<ShellBridge>,
    hwnd_raw: isize,
    last_saved_window: Option<WindowState>,
    last_window_change: Option<Instant>,
    config_dirty_since: Option<Instant>,
    file_cache: ModelFileCache,
    icon_tex_off: egui::TextureHandle,
    icon_tex_on: egui::TextureHandle,
    last_viewport_active: bool,
    applied_dark_mode: bool,
    pending_start_minimized: bool,
    recording_hotkey: Option<HotkeyTarget>,
    hotkey_hint: Option<String>,
    browsing_folder: Arc<AtomicBool>,
    settings_open: bool,
    settings_tab: SettingsTab,
    show_custom_model_url: bool,
    confirm_delete_model: Option<PathBuf>,
    last_fix_copied: Option<(&'static str, Instant)>,
    history_index: usize,
    cached_fix_history: VecDeque<LastFixDiff>,
    seen_history_version: u64,
    active_tab: ActiveTab,
    doc_state: DocReviewUiState,
    ignore_state: IgnoreWordsUiState,
    update_state: UpdateUiState,
    accessibility_trusted: bool,
    accessibility_checked_at: Option<Instant>,
}

impl KeyboardLlmApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let config = load_config();
        let dark_mode = config.dark_mode;
        install_fonts(&cc.egui_ctx);
        apply_theme_visuals(&cc.egui_ctx, dark_mode);

        let initial_window = config.window;
        let url_input = config.model_url.clone();
        let effective_dir = effective_model_dir(&config);
        let dir_input = effective_dir.to_string_lossy().into_owned();
        let doc_state = DocReviewUiState::new(&config);

        let shared_url = Arc::new(Mutex::new(url_input.clone()));
        let shared_dir = Arc::new(Mutex::new(effective_dir));
        let shared_compute_mode = Arc::new(Mutex::new(config.compute_mode));
        let shared_hotkey = Arc::new(Mutex::new(config.hotkey));
        let shared_fix_wrong_words = Arc::new(AtomicBool::new(config.fix_wrong_words));
        let norm_initial_url = normalize_model_url(&config.model_url).ok();
        let initial_supports_wrong = supports_wrong_word_fix(norm_initial_url.as_deref());
        let initial_supports_rewrite = supports_rewrite_clarity(norm_initial_url.as_deref());
        let shared_model_supports_wrong_words = Arc::new(AtomicBool::new(initial_supports_wrong));
        let shared_model_supports_rewrite_clarity =
            Arc::new(AtomicBool::new(initial_supports_rewrite));
        let shared_standby = Arc::new(AtomicBool::new(false));
        let shared_idle_unload_minutes = Arc::new(AtomicU32::new(config.idle_unload_minutes));
        let shared_show_notifications = Arc::new(AtomicBool::new(config.show_notifications));
        let shared_show_diff_popup = Arc::new(AtomicBool::new(config.show_diff_popup));
        let shared_diff_popup_dismiss =
            Arc::new(AtomicU32::new(config.diff_popup_dismiss.encode_u32()));
        let shared_dark_mode = Arc::new(AtomicBool::new(config.dark_mode));
        let shared_recording = Arc::new(AtomicBool::new(false));
        let doc_review_busy = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Mutex::new(SharedState::default()));

        let tex_off = cc.egui_ctx.load_texture(
            "kbd_emblem_off",
            egui::ColorImage::from_rgba_unmultiplied(
                [128, 128],
                &icon_render::render_keyboard_rgba(128, false),
            ),
            egui::TextureOptions::LINEAR,
        );
        let tex_on = cc.egui_ctx.load_texture(
            "kbd_emblem_on",
            egui::ColorImage::from_rgba_unmultiplied(
                [128, 128],
                &icon_render::render_keyboard_rgba(128, true),
            ),
            egui::TextureOptions::LINEAR,
        );

        let (ctrl_tx, ctrl_rx) = mpsc::channel();

        let hwnd_raw = cc
            .window_handle()
            .ok()
            .and_then(|h| match h.as_raw() {
                RawWindowHandle::AppKit(a) => Some(a.ns_view.as_ptr() as isize),
                _ => None,
            })
            .unwrap_or(0);

        if hwnd_raw != 0 {
            set_window_dark_titlebar(hwnd_raw, dark_mode);
        }

        if let Some(ws) = initial_window {
            if hwnd_raw != 0 {
                restore_window_position(hwnd_raw, ws.x, ws.y);
                if ws.maximized {
                    cc.egui_ctx
                        .send_viewport_cmd(egui::ViewportCommand::Maximized(true));
                }
            }
        }

        let shell = if hwnd_raw != 0 {
            let tx_shell = ctrl_tx.clone();
            let ctx_shell = cc.egui_ctx.clone();
            ShellBridge::install(
                hwnd_raw,
                config
                    .hotkey
                    .map(|b| b.display_label())
                    .unwrap_or_default(),
                Arc::new(move |cmd| {
                    let msg = match cmd {
                        ShellCommand::ToggleOnOff => CtrlCmd::ToggleOnOff,
                        ShellCommand::TurnOff => CtrlCmd::TurnOff,
                        ShellCommand::ToggleWrongWords => CtrlCmd::ToggleWrongWords,
                        ShellCommand::OpenSettings => CtrlCmd::OpenSettings,
                        ShellCommand::ShowWindow => CtrlCmd::ShowWindow,
                        ShellCommand::Quit => CtrlCmd::Quit,
                    };
                    let _ = tx_shell.send(msg);
                    ctx_shell.request_repaint();
                }),
            )
            .ok()
        } else {
            None
        };

        let llm = Arc::new(LlmHandle::spawn());
        llm.set_ignore_words(config.ignore_words.clone());

        let tx_hk = ctrl_tx.clone();
        let ctx_hk = cc.egui_ctx.clone();
        let hotkey = HotkeyController::spawn(
            Arc::clone(&llm),
            Arc::clone(&shared_fix_wrong_words),
            Arc::clone(&shared_model_supports_wrong_words),
            Arc::clone(&shared_model_supports_rewrite_clarity),
            Arc::clone(&shared_standby),
            Arc::clone(&shared_recording),
            Arc::clone(&doc_review_busy),
            Arc::new(move |evt| {
                let _ = tx_hk.send(CtrlCmd::Hotkey(evt));
                ctx_hk.request_repaint();
            }),
        )
        .expect("Failed to start global hotkey listener");

        let state_ctrl = Arc::clone(&state);
        let url_ctrl = Arc::clone(&shared_url);
        let dir_ctrl = Arc::clone(&shared_dir);
        let compute_ctrl = Arc::clone(&shared_compute_mode);
        let hk_ctrl = Arc::clone(&shared_hotkey);
        let ww_ctrl = Arc::clone(&shared_fix_wrong_words);
        let model_wrong_ctrl = Arc::clone(&shared_model_supports_wrong_words);
        let model_rewrite_ctrl = Arc::clone(&shared_model_supports_rewrite_clarity);
        let standby_ctrl = Arc::clone(&shared_standby);
        let idle_ctrl = Arc::clone(&shared_idle_unload_minutes);
        let notif_ctrl = Arc::clone(&shared_show_notifications);
        let diff_popup_ctrl = Arc::clone(&shared_show_diff_popup);
        let diff_popup_dismiss_ctrl = Arc::clone(&shared_diff_popup_dismiss);
        let dark_mode_ctrl = Arc::clone(&shared_dark_mode);
        let doc_busy_ctrl = Arc::clone(&doc_review_busy);
        let llm_ctrl = Arc::clone(&llm);
        let init_power_hk = config.toggle_power_hotkey;
        let init_rw_hk = config.rewrite_hotkey;
        let tx_ctrl = ctrl_tx.clone();
        let shell_ctrl = shell.clone();
        let ctx_ctrl = cc.egui_ctx.clone();

        let ctrl_join = thread::Builder::new()
            .name("app-controller".to_string())
            .spawn(move || {
                controller_loop(
                    ctrl_rx,
                    tx_ctrl,
                    state_ctrl,
                    url_ctrl,
                    dir_ctrl,
                    compute_ctrl,
                    hk_ctrl,
                    init_power_hk,
                    init_rw_hk,
                    ww_ctrl,
                    model_wrong_ctrl,
                    model_rewrite_ctrl,
                    standby_ctrl,
                    idle_ctrl,
                    notif_ctrl,
                    diff_popup_ctrl,
                    diff_popup_dismiss_ctrl,
                    dark_mode_ctrl,
                    doc_busy_ctrl,
                    llm_ctrl,
                    hotkey,
                    shell_ctrl,
                    ctx_ctrl,
                );
            })
            .expect("Failed to spawn controller thread");

        if config.auto_load_on_launch {
            if let Some(norm) = norm_initial_url.as_deref() {
                let dir = effective_model_dir(&config);
                if local_model_path(&dir, norm).exists() {
                    let _ = ctrl_tx.send(CtrlCmd::TurnOn(
                        norm.to_string(),
                        dir,
                        config.compute_mode,
                    ));
                }
            }
        }

        let show_custom_model_url = norm_initial_url
            .as_deref()
            .is_some_and(|u| !is_local_model_url(u) && preset_for_url(Some(u)).is_none());

        let pending_start_minimized = config.start_minimized && shell.is_some();

        Self {
            config,
            url_input,
            dir_input,
            shared_url,
            shared_dir,
            shared_compute_mode,
            shared_hotkey,
            shared_fix_wrong_words,
            shared_model_supports_wrong_words,
            shared_model_supports_rewrite_clarity,
            shared_idle_unload_minutes,
            shared_show_notifications,
            shared_show_diff_popup,
            shared_diff_popup_dismiss,
            shared_dark_mode,
            shared_recording,
            doc_review_busy,
            llm,
            state,
            ctrl_tx,
            ctrl_join: Some(ctrl_join),
            shell,
            hwnd_raw,
            last_saved_window: initial_window,
            last_window_change: None,
            config_dirty_since: None,
            file_cache: ModelFileCache::default(),
            icon_tex_off: tex_off,
            icon_tex_on: tex_on,
            last_viewport_active: false,
            applied_dark_mode: dark_mode,
            pending_start_minimized,
            recording_hotkey: None,
            hotkey_hint: None,
            browsing_folder: Arc::new(AtomicBool::new(false)),
            settings_open: false,
            settings_tab: SettingsTab::General,
            show_custom_model_url,
            confirm_delete_model: None,
            last_fix_copied: None,
            history_index: 0,
            cached_fix_history: VecDeque::new(),
            seen_history_version: 0,
            active_tab: ActiveTab::LiveFix,
            doc_state,
            ignore_state: IgnoreWordsUiState::default(),
            update_state: UpdateUiState::default(),
            accessibility_trusted: crate::hotkey::is_accessibility_trusted(),
            accessibility_checked_at: Some(Instant::now()),
        }
    }

    fn cancel_update_download(&mut self) {
        if let Some(cancel) = self.update_state.cancel.as_ref() {
            cancel.store(true, Ordering::Relaxed);
        }
    }

    fn start_update_check(&mut self, ctx: &egui::Context) {
        if matches!(
            self.update_state.phase,
            UpdatePhase::Checking | UpdatePhase::Downloading { .. }
        ) {
            return;
        }
        self.cancel_update_download();
        let (tx, rx) = mpsc::channel();
        self.update_state.rx = Some(rx);
        self.update_state.cancel = None;
        self.update_state.phase = UpdatePhase::Checking;
        let ctx_c = ctx.clone();
        if thread::Builder::new()
            .name("update-check".to_string())
            .spawn(move || {
                let res = check_for_updates(env!("CARGO_PKG_VERSION"));
                let _ = tx.send(UpdateEvent::CheckDone(res));
                ctx_c.request_repaint();
            })
            .is_err()
        {
            self.update_state.rx = None;
            self.update_state.phase = UpdatePhase::Error {
                message: "Could not start background update check thread".to_string(),
                retry_info: None,
            };
        }
    }

    fn start_update_download(&mut self, info: ReleaseInfo, ctx: &egui::Context) {
        self.cancel_update_download();
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_c = Arc::clone(&cancel);
        let total = info.asset_size;
        let info_c = info.clone();
        let ctx_c = ctx.clone();

        self.update_state.rx = Some(rx);
        self.update_state.cancel = Some(cancel);
        self.update_state.phase = UpdatePhase::Downloading {
            info,
            downloaded: 0,
            total,
            speed_bps: 0.0,
        };

        if thread::Builder::new()
            .name("update-download".to_string())
            .spawn(move || {
                let tx_prog = tx.clone();
                let ctx_prog = ctx_c.clone();
                let res = download_update(&info_c, cancel_c, move |p| {
                    let _ = tx_prog.send(UpdateEvent::DownloadProgress(p));
                    ctx_prog.request_repaint();
                });
                let _ = tx.send(UpdateEvent::DownloadDone(res));
                ctx_c.request_repaint();
            })
            .is_err()
        {
            let retry = match &self.update_state.phase {
                UpdatePhase::Downloading { info, .. } => Some(info.clone()),
                _ => None,
            };
            self.update_state.rx = None;
            self.update_state.cancel = None;
            self.update_state.phase = UpdatePhase::Error {
                message: "Could not start background update download thread".to_string(),
                retry_info: retry,
            };
        }
    }

    fn poll_update_events(&mut self, ctx: &egui::Context) {
        let mut drained = Vec::new();
        let mut disconnected = false;
        if let Some(rx) = self.update_state.rx.as_ref() {
            loop {
                match rx.try_recv() {
                    Ok(evt) => drained.push(evt),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        for evt in drained {
            match evt {
                UpdateEvent::CheckDone(res) => {
                    self.update_state.rx = None;
                    self.update_state.cancel = None;
                    match res {
                        Ok(UpdateCheckOutcome::UpToDate { latest, .. }) => {
                            self.update_state.phase = UpdatePhase::UpToDate {
                                checked_version: latest,
                            };
                        }
                        Ok(UpdateCheckOutcome::UpdateAvailable(info)) => {
                            self.update_state.phase = UpdatePhase::Available(info);
                        }
                        Err(err) => {
                            self.update_state.phase = UpdatePhase::Error {
                                message: err.to_string(),
                                retry_info: None,
                            };
                        }
                    }
                }
                UpdateEvent::DownloadProgress(p) => {
                    if let UpdatePhase::Downloading {
                        downloaded,
                        total,
                        speed_bps,
                        ..
                    } = &mut self.update_state.phase
                    {
                        *downloaded = p.downloaded;
                        if p.total.is_some() {
                            *total = p.total;
                        }
                        *speed_bps = p.speed_bps;
                    }
                }
                UpdateEvent::DownloadDone(res) => {
                    self.update_state.rx = None;
                    self.update_state.cancel = None;
                    let current_info = match &self.update_state.phase {
                        UpdatePhase::Downloading { info, .. } => Some(info.clone()),
                        _ => None,
                    };
                    match res {
                        Ok(path) => {
                            if let Some(info) = current_info {
                                self.update_state.phase = UpdatePhase::Downloaded { info, path };
                            }
                        }
                        Err(err) => {
                            let msg = err.to_string();
                            if msg.contains("cancelled") {
                                if let Some(info) = current_info {
                                    self.update_state.phase = UpdatePhase::Available(info);
                                } else {
                                    self.update_state.phase = UpdatePhase::Idle;
                                }
                            } else {
                                self.update_state.phase = UpdatePhase::Error {
                                    message: msg,
                                    retry_info: current_info,
                                };
                            }
                        }
                    }
                }
            }
        }
        if disconnected && self.update_state.rx.is_some() {
            self.update_state.rx = None;
            self.update_state.cancel = None;
            match &self.update_state.phase {
                UpdatePhase::Checking => {
                    self.update_state.phase = UpdatePhase::Error {
                        message: "Update check stopped unexpectedly".to_string(),
                        retry_info: None,
                    };
                }
                UpdatePhase::Downloading { info, .. } => {
                    self.update_state.phase = UpdatePhase::Error {
                        message: "Update download stopped unexpectedly".to_string(),
                        retry_info: Some(info.clone()),
                    };
                }
                _ => {}
            }
        }
        if matches!(
            self.update_state.phase,
            UpdatePhase::Checking | UpdatePhase::Downloading { .. }
        ) {
            ctx.request_repaint_after(Duration::from_millis(120));
        }
    }

    fn track_window_geometry(&mut self, ctx: &egui::Context) {
        let Some((x, y, is_min, is_max)) = get_window_placement_state(self.hwnd_raw) else {
            return;
        };
        if is_min || x < -30000 || y < -30000 {
            return;
        }
        let size = ctx
            .input(|i| i.viewport().inner_rect.map(|r| r.size()))
            .unwrap_or_else(|| ctx.screen_rect().size());
        if size.x < 400.0 || size.y < 400.0 {
            return;
        }

        let next = if is_max {
            let prev = self.config.window.unwrap_or(WindowState {
                x,
                y,
                width: size.x.max(470.0),
                height: size.y.max(595.0),
                maximized: true,
            });
            WindowState {
                maximized: true,
                ..prev
            }
        } else {
            WindowState {
                x,
                y,
                width: size.x.max(470.0),
                height: size.y.max(595.0),
                maximized: false,
            }
        };

        if self.config.window != Some(next) {
            self.config.window = Some(next);
            self.last_window_change = Some(Instant::now());
        } else if let Some(changed_at) = self.last_window_change {
            if self.config.window != self.last_saved_window
                && changed_at.elapsed() >= Duration::from_millis(600)
            {
                self.last_saved_window = self.config.window;
                self.last_window_change = None;
                self.save_current_config();
            }
        }
    }

    fn save_current_config(&mut self) {
        self.config_dirty_since = None;
        let _ = save_config(&self.config);
    }

    fn mark_config_dirty(&mut self, ctx: &egui::Context) {
        self.config_dirty_since = Some(Instant::now());
        ctx.request_repaint_after(Duration::from_millis(420));
    }

    fn flush_dirty_config(&mut self, force: bool) {
        if let Some(dirty_at) = self.config_dirty_since {
            if force || dirty_at.elapsed() >= Duration::from_millis(400) {
                self.save_current_config();
            }
        }
    }

    fn apply_storage_dir(&mut self, dir: PathBuf) {
        let default_dir = default_model_dir();
        if dir == default_dir {
            self.config.model_dir = None;
        } else {
            self.config.model_dir = Some(dir.to_string_lossy().into_owned());
        }
        self.dir_input = dir.to_string_lossy().into_owned();
        *self.shared_dir.lock().unwrap() = dir;
        self.file_cache.invalidate();
        self.save_current_config();
    }

    fn apply_model_url(&mut self, url: &str) {
        self.url_input = url.to_string();
        self.config.model_url = self.url_input.clone();
        *self.shared_url.lock().unwrap() = self.url_input.clone();
        self.file_cache.invalidate();
        self.save_current_config();
    }

    fn current_storage_dir(&self) -> PathBuf {
        let trimmed = self.dir_input.trim();
        if trimmed.is_empty() {
            default_model_dir()
        } else {
            PathBuf::from(trimmed)
        }
    }

    fn toggle_recording(&mut self, target: HotkeyTarget) {
        if self.recording_hotkey == Some(target) {
            self.recording_hotkey = None;
            self.hotkey_hint = None;
        } else {
            self.recording_hotkey = Some(target);
            self.hotkey_hint = Some(
                "Use Ctrl, Option, Shift, or Cmd + key, F1–F12, or Delete/Backspace to unbind"
                    .to_string(),
            );
        }
        self.shared_recording
            .store(self.recording_hotkey.is_some(), Ordering::Relaxed);
    }

    fn unbind_hotkey(&mut self, target: HotkeyTarget) {
        match target {
            HotkeyTarget::Fix => {
                self.config.hotkey = None;
                *self.shared_hotkey.lock().unwrap() = None;
                self.save_current_config();
                let _ = self.ctrl_tx.send(CtrlCmd::UpdateHotkey(None));
            }
            HotkeyTarget::TogglePower => {
                self.config.toggle_power_hotkey = None;
                self.save_current_config();
                let _ = self.ctrl_tx.send(CtrlCmd::UpdateTogglePowerHotkey(None));
            }
            HotkeyTarget::Rewrite => {
                self.config.rewrite_hotkey = None;
                self.save_current_config();
                let _ = self.ctrl_tx.send(CtrlCmd::UpdateRewriteHotkey(None));
            }
        }
    }

    fn find_hotkey_conflict(
        &self,
        target: HotkeyTarget,
        candidate: HotkeyBinding,
    ) -> Option<&'static str> {
        let existing: [(HotkeyTarget, &'static str, Option<HotkeyBinding>); 3] = [
            (HotkeyTarget::Fix, "Fix", self.config.hotkey),
            (
                HotkeyTarget::TogglePower,
                "On / Off",
                self.config.toggle_power_hotkey,
            ),
            (
                HotkeyTarget::Rewrite,
                "Rewrite clarity",
                self.config.rewrite_hotkey,
            ),
        ];
        existing
            .into_iter()
            .find(|(t, _, b)| *t != target && *b == Some(candidate))
            .map(|(_, name, _)| name)
    }

    fn handle_hotkey_recording(&mut self, ctx: &egui::Context) {
        let Some(target) = self.recording_hotkey else {
            return;
        };
        if ctx.wants_keyboard_input() {
            self.recording_hotkey = None;
            self.shared_recording.store(false, Ordering::Relaxed);
            self.hotkey_hint = None;
            return;
        }
        let events = ctx.input(|i| i.events.clone());
        for ev in events {
            if let egui::Event::Key {
                key,
                pressed: true,
                repeat: false,
                modifiers,
                ..
            } = ev
            {
                if key == egui::Key::Escape {
                    self.recording_hotkey = None;
                    self.shared_recording.store(false, Ordering::Relaxed);
                    self.hotkey_hint = None;
                    return;
                }
                if key == egui::Key::Backspace
                    && !modifiers.ctrl
                    && !modifiers.alt
                    && !modifiers.shift
                    && !modifiers.command
                    && !modifiers.mac_cmd
                {
                    self.recording_hotkey = None;
                    self.shared_recording.store(false, Ordering::Relaxed);
                    self.hotkey_hint = None;
                    self.unbind_hotkey(target);
                    return;
                }
                if let Some(vk) = egui_key_to_vk(key) {
                    let candidate = HotkeyBinding {
                        ctrl: modifiers.ctrl,
                        alt: modifiers.alt,
                        shift: modifiers.shift,
                        win: modifiers.mac_cmd,
                        vk,
                    };
                    if !candidate.is_valid() {
                        self.hotkey_hint =
                            Some("Add Ctrl, Option, Shift, or Cmd (or use F1–F12)".to_string());
                        continue;
                    }
                    if let Some(conflict_name) = self.find_hotkey_conflict(target, candidate) {
                        self.hotkey_hint =
                            Some(format!("Already used by {conflict_name} hotkey"));
                        return;
                    }
                    self.recording_hotkey = None;
                    self.shared_recording.store(false, Ordering::Relaxed);
                    self.hotkey_hint = None;
                    match target {
                        HotkeyTarget::Fix => {
                            self.config.hotkey = Some(candidate);
                            *self.shared_hotkey.lock().unwrap() = Some(candidate);
                            self.save_current_config();
                            let _ = self.ctrl_tx.send(CtrlCmd::UpdateHotkey(Some(candidate)));
                        }
                        HotkeyTarget::TogglePower => {
                            self.config.toggle_power_hotkey = Some(candidate);
                            self.save_current_config();
                            let _ = self
                                .ctrl_tx
                                .send(CtrlCmd::UpdateTogglePowerHotkey(Some(candidate)));
                        }
                        HotkeyTarget::Rewrite => {
                            self.config.rewrite_hotkey = Some(candidate);
                            self.save_current_config();
                            let _ = self
                                .ctrl_tx
                                .send(CtrlCmd::UpdateRewriteHotkey(Some(candidate)));
                        }
                    }
                    return;
                }
            }
        }
    }

    fn persist_pending_on_exit(&mut self) {
        let latest_ww = self.shared_fix_wrong_words.load(Ordering::Relaxed);
        let ww_changed = self.config.fix_wrong_words != latest_ww;
        if ww_changed {
            self.config.fix_wrong_words = latest_ww;
        }
        if ww_changed
            || self.config_dirty_since.is_some()
            || self.config.window != self.last_saved_window
        {
            self.save_current_config();
            self.last_saved_window = self.config.window;
        }
    }

    fn has_unsaved_doc_changes(&self) -> bool {
        self.doc_state
            .doc
            .as_ref()
            .is_some_and(LoadedDocument::has_unsaved_accepted_changes)
    }

    fn close_review_doc_now(&mut self) {
        if self.doc_state.running {
            self.doc_state.error =
                Some("Cancel the active document review before closing this file.".to_string());
            return;
        }
        self.doc_state.pending_start_after_load = None;
        self.doc_state.pending_load_seen_busy = false;
        self.doc_state.editing_item = None;
        self.doc_state.doc = None;
        self.doc_state.doc_generation = self.doc_state.doc_generation.wrapping_add(1);
        self.doc_state.current_batch = 0;
        self.doc_state.error = None;
        self.doc_state.notice = None;
    }

    fn request_close_review_doc(&mut self) {
        if self.doc_state.running {
            self.doc_state.error =
                Some("Cancel the active document review before closing this file.".to_string());
            return;
        }
        if self.has_unsaved_doc_changes() {
            self.doc_state.pending_discard_action = Some(PendingDocAction::CloseDoc);
        } else {
            self.close_review_doc_now();
        }
    }

    fn request_load_review_doc(&mut self, path: PathBuf) {
        if self.doc_state.running {
            self.doc_state.error =
                Some("Cancel the active document review before opening another file.".to_string());
            return;
        }
        if self.doc_state.saving_as.load(Ordering::Relaxed) {
            self.doc_state.error =
                Some("Finish or cancel the Save As dialog before opening another file.".to_string());
            return;
        }
        if self.has_unsaved_doc_changes() {
            self.doc_state.pending_discard_action = Some(PendingDocAction::LoadDoc(path));
        } else {
            self.load_review_doc(path);
        }
    }

    fn load_review_doc(&mut self, path: PathBuf) {
        if self.doc_state.running {
            self.doc_state.error =
                Some("Cancel the active document review before opening another file.".to_string());
            return;
        }
        if self.doc_state.saving_as.load(Ordering::Relaxed) {
            self.doc_state.error =
                Some("Finish or cancel the Save As dialog before opening another file.".to_string());
            return;
        }
        self.doc_state.pending_start_after_load = None;
        self.doc_state.pending_load_seen_busy = false;
        self.doc_state.editing_item = None;
        self.doc_state.error = None;
        self.doc_state.notice = None;
        match LoadedDocument::load(path) {
            Ok(doc) => {
                if let Err(lock_err) = check_file_not_locked(&doc.path) {
                    self.doc_state.error = Some(lock_err.to_string());
                } else {
                    self.doc_state.notice = Some(format!(
                        "Loaded {} ({} batch{}, {} paragraph{})",
                        doc.path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("document"),
                        doc.batches.len(),
                        if doc.batches.len() == 1 { "" } else { "es" },
                        doc.items.len(),
                        if doc.items.len() == 1 { "" } else { "s" },
                    ));
                }
                self.doc_state.doc = Some(doc);
                self.doc_state.doc_generation = self.doc_state.doc_generation.wrapping_add(1);
                self.doc_state.current_batch = 0;
            }
            Err(err) => {
                self.doc_state.error = Some(err.to_string());
            }
        }
    }

    fn execute_pending_doc_action(&mut self, action: PendingDocAction, ctx: &egui::Context) {
        match action {
            PendingDocAction::CloseDoc => self.close_review_doc_now(),
            PendingDocAction::LoadDoc(path) => self.load_review_doc(path),
            PendingDocAction::QuitApp => {
                self.doc_state.confirmed_quit = true;
                self.state.lock().unwrap().force_quit = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
    }

    fn apply_backup_dir(&mut self, dir: PathBuf) {
        if probe_dir_writable(&dir) {
            if dir == default_backup_dir() {
                self.config.backup_dir = None;
            } else {
                self.config.backup_dir = Some(dir.to_string_lossy().into_owned());
            }
            self.doc_state.resolved_backup = resolve_backup_dir(self.config.backup_dir.as_deref());
            self.doc_state.backup_dir_input =
                self.doc_state.resolved_backup.path.to_string_lossy().into_owned();
            self.doc_state.error = None;
            self.save_current_config();
        } else {
            self.config.backup_dir = None;
            self.doc_state.resolved_backup = resolve_backup_dir(None);
            self.doc_state.backup_dir_input =
                self.doc_state.resolved_backup.path.to_string_lossy().into_owned();
            self.doc_state.error = Some(format!(
                "Backup folder {} is not writable; using {}",
                dir.display(),
                self.doc_state.resolved_backup.path.display()
            ));
            self.save_current_config();
        }
    }

    fn start_doc_review(&mut self, scope: ReviewScope, ctx: &egui::Context) {
        let Some(doc) = self.doc_state.doc.as_ref() else {
            return;
        };
        if doc.batches.is_empty() {
            self.doc_state.notice = Some("No editable paragraphs found in this file.".to_string());
            return;
        }
        if let Err(lock_err) = check_file_not_locked(&doc.path) {
            self.doc_state.error = Some(lock_err.to_string());
            return;
        }
        self.doc_state.editing_item = None;

        let (work_items, total_batches) = doc.build_work_items(scope, self.doc_state.current_batch);

        let total_items = work_items.len();
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let preserve_markdown = doc.format == DocFormat::Markdown;
        let auto_accept_unflagged = scope == ReviewScope::WholeFile;
        let (active_supports_wrong, active_supports_rewrite) = {
            let s = self.state.lock().unwrap();
            let wrong = s
                .active_model_path
                .as_deref()
                .map(model_path_supports_wrong_word_fix)
                .unwrap_or_else(|| {
                    supports_wrong_word_fix(normalize_model_url(&self.url_input).ok().as_deref())
                });
            let rewrite = s
                .active_model_path
                .as_deref()
                .map(model_path_supports_rewrite_clarity)
                .unwrap_or_else(|| {
                    supports_rewrite_clarity(normalize_model_url(&self.url_input).ok().as_deref())
                });
            (wrong, rewrite)
        };
        let effective_mode = match self.doc_state.prompt_mode {
            PromptMode::GrammarAndWrongWords if !active_supports_wrong => PromptMode::GrammarOnly,
            PromptMode::RewriteClarity if !active_supports_rewrite => PromptMode::GrammarOnly,
            other => other,
        };

        match spawn_review_worker(
            Arc::clone(&self.llm),
            work_items,
            total_batches,
            effective_mode,
            preserve_markdown,
            auto_accept_unflagged,
            Arc::clone(&cancel),
            Arc::clone(&self.doc_review_busy),
            tx,
            ctx.clone(),
        ) {
            Ok(handle) => {
                self.doc_state.running = true;
                self.doc_state.active_run_prompt_mode = effective_mode;
                self.state.lock().unwrap().doc_review_cancel = Some(Arc::clone(&cancel));
                self.doc_state.cancel = Some(cancel);
                self.doc_state.worker_rx = Some(rx);
                self.doc_state.worker_join = Some(handle);
                self.doc_state.progress_batch = 0;
                self.doc_state.progress_total_batches = total_batches;
                self.doc_state.progress_done = 0;
                self.doc_state.progress_total = total_items;
                self.doc_state.error = None;
                self.doc_state.notice = None;
                if let Some(sh) = self.shell.as_ref() {
                    sh.set_progress(TaskbarProgress::Indeterminate);
                }
            }
            Err(err) => {
                self.doc_state.error = Some(err.to_string());
            }
        }
    }

    fn request_start_doc_review(
        &mut self,
        scope: ReviewScope,
        phase: &AppPhase,
        preview_cached: bool,
        ctx: &egui::Context,
    ) {
        if self.doc_state.running {
            return;
        }
        let Some(doc) = self.doc_state.doc.as_ref() else {
            self.doc_state.error = Some("Load a .txt, .md, or .docx file first.".to_string());
            return;
        };
        if doc.batches.is_empty() {
            self.doc_state.notice = Some("No editable paragraphs found in this file.".to_string());
            return;
        }
        if let Err(lock_err) = check_file_not_locked(&doc.path) {
            self.doc_state.error = Some(lock_err.to_string());
            return;
        }

        match phase {
            AppPhase::On { .. } => self.start_doc_review(scope, ctx),
            AppPhase::Off | AppPhase::Standby => {
                if preview_cached {
                    self.state.lock().unwrap().error = None;
                    self.doc_state.error = None;
                    self.doc_state.notice =
                        Some("Loading model to start document review...".to_string());
                    self.doc_state.pending_start_after_load = Some(scope);
                    self.doc_state.pending_load_seen_busy = false;
                    let url = self.url_input.clone();
                    if let Ok(norm) = normalize_model_url(&url) {
                        self.url_input = norm.clone();
                        self.config.model_url = norm.clone();
                        *self.shared_url.lock().unwrap() = norm;
                        self.save_current_config();
                    }
                    let dir = self.current_storage_dir();
                    let _ = self.ctrl_tx.send(CtrlCmd::TurnOn(
                        self.url_input.clone(),
                        dir,
                        self.config.compute_mode,
                    ));
                } else {
                    self.doc_state.error = Some(
                        "No local model downloaded yet. Download a model in Live Fix first."
                            .to_string(),
                    );
                }
            }
            _ => {
                self.doc_state.error =
                    Some("Model is currently busy — wait a moment and try again.".to_string());
            }
        }
    }

    fn perform_save(&mut self) -> bool {
        let Some(doc) = self.doc_state.doc.as_ref() else {
            return false;
        };
        if !doc.has_unsaved_accepted_changes() {
            self.doc_state.notice =
                Some("No accepted suggestions yet — click Accept on items to save.".to_string());
            return false;
        }
        self.doc_state.editing_item = None;

        self.doc_state.resolved_backup = resolve_backup_dir(self.config.backup_dir.as_deref());
        self.doc_state.backup_dir_input =
            self.doc_state.resolved_backup.path.to_string_lossy().into_owned();
        let target_path = doc.path.clone();

        match save_document(
            doc,
            &self.doc_state.resolved_backup.path,
            self.config.backup_keep_count,
        ) {
            Ok(backup_path) => {
                let backup_name = backup_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("backup");
                if let Ok(reloaded) = LoadedDocument::load(target_path) {
                    let max_b = reloaded.batches.len().saturating_sub(1);
                    self.doc_state.current_batch = self.doc_state.current_batch.min(max_b);
                    self.doc_state.doc = Some(reloaded);
                    self.doc_state.doc_generation = self.doc_state.doc_generation.wrapping_add(1);
                }
                self.doc_state.error = None;
                self.doc_state.notice = Some(format!("Saved cleanly · Backup: {backup_name}"));
                true
            }
            Err(err) => {
                self.doc_state.error = Some(err.to_string());
                false
            }
        }
    }

    fn perform_save_as(&mut self, expected_gen: u64, dest: PathBuf) {
        if self.doc_state.running {
            self.doc_state.error =
                Some("Cancel the active document review before saving a copy.".to_string());
            return;
        }
        if expected_gen != self.doc_state.doc_generation {
            self.doc_state.notice =
                Some("Document changed while Save As was open — copy not saved.".to_string());
            return;
        }
        let Some(doc) = self.doc_state.doc.as_ref() else {
            return;
        };
        match save_document_as(doc, &dest) {
            Ok(()) => {
                if let Ok(reloaded) = LoadedDocument::load(dest.clone()) {
                    let max_b = reloaded.batches.len().saturating_sub(1);
                    self.doc_state.current_batch = self.doc_state.current_batch.min(max_b);
                    self.doc_state.doc = Some(reloaded);
                    self.doc_state.doc_generation = self.doc_state.doc_generation.wrapping_add(1);
                }
                self.doc_state.error = None;
                self.doc_state.notice = Some(format!("Saved copy to {}", dest.display()));
            }
            Err(err) => {
                self.doc_state.error = Some(err.to_string());
            }
        }
    }

    fn poll_doc_review_events(
        &mut self,
        ctx: &egui::Context,
        phase: &AppPhase,
        phase_error: Option<&String>,
    ) {
        let picked_doc = self.doc_state.picked_doc_slot.lock().unwrap().take();
        if let Some(path) = picked_doc {
            self.request_load_review_doc(path);
        }

        let picked_backup = self.doc_state.picked_backup_slot.lock().unwrap().take();
        if let Some(dir) = picked_backup {
            self.apply_backup_dir(dir);
        }

        let save_as_dest = self.doc_state.save_as_slot.lock().unwrap().take();
        if let Some((expected_gen, dest)) = save_as_dest {
            self.perform_save_as(expected_gen, dest);
        }

        if self.active_tab == ActiveTab::ReviewDocs
            && !self.doc_state.saving_as.load(Ordering::Relaxed)
            && !self.doc_state.picking_doc.load(Ordering::Relaxed)
        {
            let dropped = ctx.input(|i| i.raw.dropped_files.clone());
            if let Some(path) = dropped.into_iter().find_map(|f| f.path) {
                self.request_load_review_doc(path);
            }
        }

        let mut events = Vec::new();
        let mut disconnected = false;
        if let Some(rx) = self.doc_state.worker_rx.as_ref() {
            loop {
                match rx.try_recv() {
                    Ok(ev) => events.push(ev),
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }

        for ev in events {
            match ev {
                DocWorkerEvent::Progress {
                    batch_index,
                    total_batches,
                    completed_items,
                    total_items,
                } => {
                    self.doc_state.progress_batch = batch_index;
                    self.doc_state.progress_total_batches = total_batches;
                    self.doc_state.progress_done = completed_items;
                    self.doc_state.progress_total = total_items;
                    if let Some(sh) = self.shell.as_ref() {
                        if total_items > 0 {
                            sh.set_progress(TaskbarProgress::Determinate {
                                current: completed_items as u64,
                                total: total_items as u64,
                            });
                        }
                    }
                }
                DocWorkerEvent::ItemDone {
                    item_index,
                    res,
                    auto_accept_unflagged,
                } => {
                    if let Some(doc) = self.doc_state.doc.as_mut() {
                        doc.apply_review_result(
                            item_index,
                            res,
                            self.doc_state.active_run_prompt_mode,
                            auto_accept_unflagged,
                        );
                    }
                }
                DocWorkerEvent::Finished { cancelled } => {
                    self.doc_state.running = false;
                    self.doc_state.cancel = None;
                    self.state.lock().unwrap().doc_review_cancel = None;
                    self.doc_state.worker_rx = None;
                    if let Some(join) = self.doc_state.worker_join.take() {
                        let _ = join.join();
                    }
                    if let Some(sh) = self.shell.as_ref() {
                        sh.set_progress(TaskbarProgress::None);
                    }
                    let flagged_pending = self
                        .doc_state
                        .doc
                        .as_ref()
                        .map(|d| d.stats().3)
                        .unwrap_or(0);
                    self.doc_state.notice = Some(if cancelled {
                        "Cancelled — completed items remain staged below; file unchanged."
                            .to_string()
                    } else if flagged_pending > 0 {
                        format!(
                            "Review complete — {flagged_pending} chunk(s) changed length by >25% and need review."
                        )
                    } else {
                        "Review complete — inspect changes below and click Save to apply."
                            .to_string()
                    });
                }
            }
        }

        if disconnected && self.doc_state.running {
            self.doc_state.running = false;
            self.doc_state.cancel = None;
            self.state.lock().unwrap().doc_review_cancel = None;
            self.doc_state.worker_rx = None;
            if let Some(join) = self.doc_state.worker_join.take() {
                let _ = join.join();
            }
            self.doc_review_busy.store(false, Ordering::Relaxed);
            if let Some(sh) = self.shell.as_ref() {
                sh.set_progress(TaskbarProgress::None);
            }
            self.doc_state.error =
                Some("Document review stopped unexpectedly before finishing.".to_string());
        }

        if let Some(pending_scope) = self.doc_state.pending_start_after_load {
            match phase {
                AppPhase::Loading | AppPhase::Downloading { .. } => {
                    self.doc_state.pending_load_seen_busy = true;
                }
                AppPhase::On { .. } => {
                    self.doc_state.pending_start_after_load = None;
                    self.doc_state.pending_load_seen_busy = false;
                    self.start_doc_review(pending_scope, ctx);
                }
                AppPhase::Off if phase_error.is_some() || self.doc_state.pending_load_seen_busy => {
                    self.doc_state.pending_start_after_load = None;
                    self.doc_state.pending_load_seen_busy = false;
                    if phase_error.is_some() {
                        self.doc_state.error = phase_error.cloned();
                    } else {
                        self.doc_state.notice = Some("Model load cancelled.".to_string());
                    }
                }
                _ => {}
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_review_docs_tab(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        theme: &ThemeColors,
        phase: &AppPhase,
        preview_cached: bool,
        model_supports_wrong_words: bool,
        model_supports_rewrite_clarity: bool,
    ) {
        let model_busy = matches!(
            phase,
            AppPhase::Downloading { .. }
                | AppPhase::Loading
                | AppPhase::Unloading
                | AppPhase::Fixing { .. }
        );
        let running = self.doc_state.running;
        let is_hovering_drop = ctx.input(|i| !i.raw.hovered_files.is_empty());

        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = egui::vec2(8.0, 10.0);

                // 1. Document Picker & Mode Card
                card_frame(theme).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);

                    ui.horizontal(|ui| {
                        ui.label(heading_with_subtitle(
                            "Document Review",
                            "(.txt, .md, .docx)",
                            15.0,
                            12.0,
                            theme,
                        ));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let picking = self.doc_state.picking_doc.load(Ordering::Relaxed);
                            let saving_as = self.doc_state.saving_as.load(Ordering::Relaxed);
                            if ui
                                .add_enabled(
                                    !running && !picking && !saving_as,
                                    egui::Button::new(text_semibold(
                                        "Browse File...",
                                        12.5,
                                        theme.text_primary,
                                    ))
                                    .fill(theme.btn_sec_bg)
                                    .stroke(egui::Stroke::new(1.0_f32, theme.border_med))
                                    .corner_radius(egui::CornerRadius::same(6))
                                    .min_size(egui::vec2(100.0, 28.0)),
                                )
                                .clicked()
                            {
                                self.doc_state.picking_doc.store(true, Ordering::Relaxed);
                                let guard = FolderPickerGuard {
                                    flag: Arc::clone(&self.doc_state.picking_doc),
                                    ctx: ctx.clone(),
                                };
                                let slot = Arc::clone(&self.doc_state.picked_doc_slot);
                                let init_dir = self
                                    .doc_state
                                    .doc
                                    .as_ref()
                                    .and_then(|d| d.path.parent().map(PathBuf::from));
                                let _ = thread::Builder::new()
                                    .name("doc-picker".to_string())
                                    .spawn(move || {
                                        let _guard = guard;
                                        if let Some(chosen) =
                                            pick_document_dialog(init_dir.as_deref())
                                        {
                                            *slot.lock().unwrap() = Some(chosen);
                                        }
                                    });
                            }
                        });
                    });

                    // Drop zone / loaded file summary
                    let drop_border = if is_hovering_drop {
                        theme.accent_fill
                    } else {
                        theme.border_subtle
                    };
                    egui::Frame::new()
                        .fill(theme.bg_callout)
                        .stroke(egui::Stroke::new(1.0_f32, drop_border))
                        .corner_radius(egui::CornerRadius::same(8))
                        .inner_margin(egui::Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            if let Some(doc) = self.doc_state.doc.as_ref() {
                                let fname = doc
                                    .path
                                    .file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("document");
                                let saving_as = self.doc_state.saving_as.load(Ordering::Relaxed);
                                let mut close_clicked = false;
                                ui.horizontal(|ui| {
                                    ui.label(text_semibold(
                                        shorten_middle(fname, 30),
                                        13.5,
                                        theme.text_primary,
                                    ))
                                    .on_hover_text(doc.path.to_string_lossy().as_ref());
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.spacing_mut().item_spacing.x = 6.0;
                                            if ui
                                                .add_enabled(
                                                    !running && !saving_as,
                                                    egui::Button::new(text_regular(
                                                        "Close",
                                                        11.5,
                                                        theme.text_muted,
                                                    ))
                                                    .fill(egui::Color32::TRANSPARENT)
                                                    .stroke(egui::Stroke::new(
                                                        1.0_f32,
                                                        theme.border_subtle,
                                                    ))
                                                    .corner_radius(egui::CornerRadius::same(5))
                                                    .min_size(egui::vec2(48.0, 22.0)),
                                                )
                                                .on_hover_text("Close loaded document")
                                                .clicked()
                                            {
                                                close_clicked = true;
                                            }
                                            ui.label(text_regular(
                                                format!(
                                                    "{} · {} batch{} · {} chunk{}",
                                                    doc.format.label(),
                                                    doc.batches.len(),
                                                    if doc.batches.len() == 1 { "" } else { "es" },
                                                    doc.items.len(),
                                                    if doc.items.len() == 1 { "" } else { "s" },
                                                ),
                                                11.5,
                                                theme.text_muted,
                                            ));
                                        },
                                    );
                                });
                                if close_clicked {
                                    self.request_close_review_doc();
                                }
                            } else {
                                let drop_rt = if is_hovering_drop {
                                    text_semibold(
                                        "Drop .txt, .md, or .docx file to load",
                                        12.5,
                                        theme.text_primary,
                                    )
                                } else {
                                    text_regular(
                                        "Drag & drop a .txt, .md, or .docx file here — or click Browse File...",
                                        12.0,
                                        theme.text_muted,
                                    )
                                };
                                ui.label(drop_rt);
                            }
                        });

                    // Prompt Mode selector
                    let effective_doc_mode = match self.doc_state.prompt_mode {
                        PromptMode::GrammarAndWrongWords if !model_supports_wrong_words => {
                            PromptMode::GrammarOnly
                        }
                        PromptMode::RewriteClarity if !model_supports_rewrite_clarity => {
                            PromptMode::GrammarOnly
                        }
                        other => other,
                    };
                    ui.horizontal(|ui| {
                        ui.label(text_semibold("Prompt Mode", 13.0, theme.text_primary));
                        if !model_supports_wrong_words || !model_supports_rewrite_clarity {
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(text_regular(
                                        "Qwen3.5-0.8B supports Grammar Only",
                                        11.0,
                                        theme.text_muted,
                                    ));
                                },
                            );
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if chip_button(
                            ui,
                            theme,
                            "Grammar Only",
                            effective_doc_mode == PromptMode::GrammarOnly,
                            !running,
                            egui::vec2(106.0, 26.0),
                            12.0,
                        )
                        .clicked()
                        {
                            self.doc_state.prompt_mode = PromptMode::GrammarOnly;
                        }
                        let wrong_word_hover = if model_supports_wrong_words {
                            "Fix spelling, grammar, obvious wrong muscle-memory words, and accidentally skipped missing words without rephrasing"
                        } else {
                            "Disabled on Qwen3.5-0.8B — switch to Qwen3.5-4B, Gemma 4 E2B, Qwen3.5-2B, or a custom model to enable"
                        };
                        if chip_button(
                            ui,
                            theme,
                            "Grammar + Wrong Words",
                            effective_doc_mode == PromptMode::GrammarAndWrongWords,
                            !running && model_supports_wrong_words,
                            egui::vec2(162.0, 26.0),
                            12.0,
                        )
                        .on_hover_text(wrong_word_hover)
                        .clicked()
                        {
                            self.doc_state.prompt_mode = PromptMode::GrammarAndWrongWords;
                        }
                        let rewrite_hover = if model_supports_rewrite_clarity {
                            "Rewrite text for clarity, flow, and conciseness while keeping the original meaning"
                        } else {
                            "Disabled on Qwen3.5-0.8B — switch to Qwen3.5-4B, Gemma 4 E2B, Qwen3.5-2B, or a custom model to enable"
                        };
                        if chip_button(
                            ui,
                            theme,
                            "Rewrite Clarity",
                            effective_doc_mode == PromptMode::RewriteClarity,
                            !running && model_supports_rewrite_clarity,
                            egui::vec2(110.0, 26.0),
                            12.0,
                        )
                        .on_hover_text(rewrite_hover)
                        .clicked()
                        {
                            self.doc_state.prompt_mode = PromptMode::RewriteClarity;
                        }
                    });

                    // Review Scope selector
                    ui.horizontal(|ui| {
                        ui.label(text_semibold("Review Scope", 13.0, theme.text_primary));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            if chip_button(
                                ui,
                                theme,
                                "Fix Whole File",
                                self.doc_state.scope == ReviewScope::WholeFile,
                                !running,
                                egui::vec2(108.0, 26.0),
                                12.0,
                            )
                            .clicked()
                            {
                                self.doc_state.scope = ReviewScope::WholeFile;
                            }
                            if chip_button(
                                ui,
                                theme,
                                "One Batch at a Time",
                                self.doc_state.scope == ReviewScope::OneBatch,
                                !running,
                                egui::vec2(144.0, 26.0),
                                12.0,
                            )
                            .clicked()
                            {
                                self.doc_state.scope = ReviewScope::OneBatch;
                            }
                        });
                    });

                    if running {
                        let tot = self.doc_state.progress_total;
                        let done = self.doc_state.progress_done;
                        let frac = if tot > 0 {
                            (done as f32 / tot as f32).clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                        let pct = (frac * 100.0).round();
                        let b_cur = (self.doc_state.progress_batch + 1)
                            .min(self.doc_state.progress_total_batches.max(1));
                        let b_tot = self.doc_state.progress_total_batches.max(1);

                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(text_semibold(
                                format!("Fixing batch {b_cur} of {b_tot} ({pct:.0}%)"),
                                13.5,
                                theme.text_primary,
                            ));
                        });
                        draw_neutral_progress_bar(ui, theme, frac, tot == 0);
                        if secondary_button(ui, theme, "Cancel", 32.0).clicked() {
                            if let Some(c) = self.doc_state.cancel.as_ref() {
                                c.store(true, Ordering::Relaxed);
                            }
                        }
                    } else if self.doc_state.pending_start_after_load.is_some() {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(text_regular(
                                "Loading model before starting review...",
                                12.0,
                                theme.text_muted,
                            ));
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui
                                        .add(
                                            egui::Button::new(text_semibold(
                                                "Cancel",
                                                11.5,
                                                theme.text_primary,
                                            ))
                                            .fill(theme.btn_sec_bg)
                                            .stroke(egui::Stroke::new(1.0_f32, theme.border_med))
                                            .corner_radius(egui::CornerRadius::same(6))
                                            .min_size(egui::vec2(66.0, 25.0)),
                                        )
                                        .clicked()
                                    {
                                        self.doc_state.pending_start_after_load = None;
                                        self.doc_state.pending_load_seen_busy = false;
                                        self.doc_state.notice =
                                            Some("Document review cancelled.".to_string());
                                    }
                                },
                            );
                        });
                    } else {
                        let picking = self.doc_state.picking_doc.load(Ordering::Relaxed);
                        let saving_as = self.doc_state.saving_as.load(Ordering::Relaxed);
                        let can_start = self.doc_state.doc.is_some()
                            && !model_busy
                            && !picking
                            && !saving_as;
                        let run_label = match self.doc_state.scope {
                            ReviewScope::OneBatch => "Review Current Batch",
                            ReviewScope::WholeFile => "Fix Whole File",
                        };
                        let clicked = ui
                            .with_layout(egui::Layout::top_down_justified(egui::Align::Center), |ui| {
                                primary_button(
                                    ui,
                                    theme,
                                    run_label,
                                    can_start,
                                    egui::vec2(ui.available_width(), 38.0),
                                    14.0,
                                )
                                .clicked()
                            })
                            .inner;
                        if clicked {
                            self.request_start_doc_review(
                                self.doc_state.scope,
                                phase,
                                preview_cached,
                                ctx,
                            );
                        }
                    }

                    if let Some(msg) = self.doc_state.notice.as_ref() {
                        ui.label(text_regular(msg, 12.0, theme.text_muted));
                    }

                    if let Some(err_msg) = self.doc_state.error.clone() {
                        egui::Frame::new()
                            .fill(theme.error_bg)
                            .stroke(egui::Stroke::new(1.0_f32, theme.error_border))
                            .corner_radius(egui::CornerRadius::same(6))
                            .inner_margin(egui::Margin::symmetric(8, 6))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(text_semibold(&err_msg, 12.0, theme.error_text));
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui.small_button("×").clicked() {
                                                self.doc_state.error = None;
                                            }
                                        },
                                    );
                                });
                            });
                    }
                });

                // 2. Review / Diff Panel
                if self.doc_state.doc.is_some() {
                    let (batch_count, cur_batch, cur_batch_words, accepted, pending_rev, flagged_pending, next_flagged) = {
                        let doc = self.doc_state.doc.as_ref().unwrap();
                        let batch_count = doc.batches.len();
                        let cur_batch = if batch_count == 0 {
                            0
                        } else {
                            self.doc_state.current_batch.min(batch_count - 1)
                        };
                        let cur_batch_words =
                            doc.batches.get(cur_batch).map_or(0, |b| b.word_count);
                        let (_reviewed, accepted, pending_rev, flagged_pending) = doc.stats();
                        let next_flagged = if flagged_pending > 0 {
                            doc.next_flagged_batch(cur_batch)
                        } else {
                            None
                        };
                        (
                            batch_count,
                            cur_batch,
                            cur_batch_words,
                            accepted,
                            pending_rev,
                            flagged_pending,
                            next_flagged,
                        )
                    };
                    self.doc_state.current_batch = cur_batch;

                    card_frame(theme).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);

                        // Navigation + Accept All / Reject All in Batch
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            if ui
                                .add_enabled(
                                    cur_batch > 0,
                                    egui::Button::new(text_semibold(
                                        "Prev",
                                        12.0,
                                        theme.text_primary,
                                    ))
                                    .fill(theme.btn_sec_bg)
                                    .stroke(egui::Stroke::new(1.0_f32, theme.border_med))
                                    .corner_radius(egui::CornerRadius::same(5))
                                    .min_size(egui::vec2(48.0, 26.0)),
                                )
                                .clicked()
                            {
                                self.doc_state.current_batch = cur_batch.saturating_sub(1);
                                self.doc_state.editing_item = None;
                            }

                            if batch_count == 0 {
                                ui.label(text_bold("Batch 0 of 0", 13.5, theme.text_primary));
                            } else {
                                ui.label(heading_with_subtitle(
                                    &format!("Batch {}/{}", cur_batch + 1, batch_count),
                                    &format!("({cur_batch_words}w)"),
                                    13.5,
                                    11.5,
                                    theme,
                                ));
                            }

                            if ui
                                .add_enabled(
                                    cur_batch + 1 < batch_count,
                                    egui::Button::new(text_semibold(
                                        "Next",
                                        12.0,
                                        theme.text_primary,
                                    ))
                                    .fill(theme.btn_sec_bg)
                                    .stroke(egui::Stroke::new(1.0_f32, theme.border_med))
                                    .corner_radius(egui::CornerRadius::same(5))
                                    .min_size(egui::vec2(48.0, 26.0)),
                                )
                                .clicked()
                            {
                                self.doc_state.current_batch = (cur_batch + 1).min(batch_count - 1);
                                self.doc_state.editing_item = None;
                            }

                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                if ui
                                    .add_enabled(
                                        !running && batch_count > 0,
                                        egui::Button::new(text_semibold(
                                            "Reject All",
                                            11.5,
                                            theme.text_muted,
                                        ))
                                        .fill(egui::Color32::TRANSPARENT)
                                        .stroke(egui::Stroke::new(1.0_f32, theme.border_subtle))
                                        .corner_radius(egui::CornerRadius::same(5))
                                        .min_size(egui::vec2(72.0, 26.0)),
                                    )
                                    .on_hover_text("Reject all suggested edits in this batch")
                                    .clicked()
                                {
                                    if let Some(d) = self.doc_state.doc.as_mut() {
                                        d.reject_all_in_batch(cur_batch);
                                    }
                                    self.doc_state.editing_item = None;
                                }

                                if ui
                                    .add_enabled(
                                        !running && batch_count > 0,
                                        egui::Button::new(text_semibold(
                                            "Accept All",
                                            11.5,
                                            theme.text_primary,
                                        ))
                                        .fill(theme.btn_sec_bg)
                                        .stroke(egui::Stroke::new(1.0_f32, theme.border_med))
                                        .corner_radius(egui::CornerRadius::same(5))
                                        .min_size(egui::vec2(76.0, 26.0)),
                                    )
                                    .on_hover_text("Accept all suggested edits in this batch")
                                    .clicked()
                                {
                                    if let Some(d) = self.doc_state.doc.as_mut() {
                                        d.accept_all_in_batch(cur_batch);
                                    }
                                    self.doc_state.editing_item = None;
                                }
                            });
                        });

                        // Summary, flagged jump, filter & optional side-by-side toggle
                        let allow_sbs = ui.available_width() >= 700.0;
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
                            ui.label(text_regular(
                                format!(
                                    "{accepted} accepted · {pending_rev} pending · {flagged_pending} flagged (>±25%)"
                                ),
                                11.5,
                                theme.text_muted,
                            ));
                            if let Some(target_batch) = next_flagged {
                                if ui
                                    .add(
                                        egui::Button::new(text_semibold(
                                            "Next Flagged ▸",
                                            11.0,
                                            theme.dot_busy,
                                        ))
                                        .fill(theme.bg_card)
                                        .stroke(egui::Stroke::new(1.0_f32, theme.dot_busy))
                                        .corner_radius(egui::CornerRadius::same(5))
                                        .min_size(egui::vec2(96.0, 22.0)),
                                    )
                                    .on_hover_text("Jump to the next batch with a >±25% length-change item")
                                    .clicked()
                                {
                                    self.doc_state.current_batch = target_batch;
                                    self.doc_state.editing_item = None;
                                }
                            }
                            if chip_button(
                                ui,
                                theme,
                                "Changed only",
                                self.doc_state.show_changed_only,
                                true,
                                egui::vec2(90.0, 22.0),
                                11.0,
                            )
                            .on_hover_text("Hide unchanged paragraphs in the current batch")
                            .clicked()
                            {
                                self.doc_state.show_changed_only =
                                    !self.doc_state.show_changed_only;
                            }
                            if allow_sbs {
                                if chip_button(
                                    ui,
                                    theme,
                                    "Inline",
                                    !self.doc_state.side_by_side,
                                    true,
                                    egui::vec2(56.0, 22.0),
                                    11.0,
                                )
                                .clicked()
                                {
                                    self.doc_state.side_by_side = false;
                                }
                                if chip_button(
                                    ui,
                                    theme,
                                    "Side-by-side",
                                    self.doc_state.side_by_side,
                                    true,
                                    egui::vec2(86.0, 22.0),
                                    11.0,
                                )
                                .clicked()
                                {
                                    self.doc_state.side_by_side = true;
                                }
                            }
                        });

                        // Collect item actions in this frame and apply after borrowing immutably
                        let mut item_actions: Vec<(usize, ReviewDecision)> = Vec::new();
                        let mut manual_apply: Option<(usize, String)> = None;
                        let mut start_edit: Option<(usize, String)> = None;
                        let mut cancel_edit = false;
                        let mut ignore_word_to_add: Option<String> = None;
                        let mut visible_count = 0usize;
                        let mut hidden_unchanged = 0usize;

                        let batch_indices: Vec<usize> = self
                            .doc_state
                            .doc
                            .as_ref()
                            .and_then(|d| d.batches.get(cur_batch))
                            .map(|b| b.item_indices.clone())
                            .unwrap_or_default();

                        for item_idx in batch_indices {
                            let item = &self.doc_state.doc.as_ref().unwrap().items[item_idx];
                            if self.doc_state.show_changed_only
                                && !item.has_change()
                                && item.error.is_none()
                            {
                                hidden_unchanged += 1;
                                continue;
                            }
                            visible_count += 1;

                            let is_editing = self
                                .doc_state
                                .editing_item
                                .as_ref()
                                .is_some_and(|(id, _)| *id == item_idx);

                            egui::Frame::new()
                                .fill(theme.bg_callout)
                                .stroke(egui::Stroke::new(1.0_f32, theme.border_subtle))
                                .corner_radius(egui::CornerRadius::same(6))
                                .inner_margin(egui::Margin::same(10))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.spacing_mut().item_spacing.y = 6.0;

                                    ui.horizontal(|ui| {
                                        ui.label(text_bold(
                                            format!("#{}", item.id + 1),
                                            12.5,
                                            theme.text_primary,
                                        ));
                                        let (status_lbl, status_col, status_bg) =
                                            if item.error.is_some() {
                                                ("Error", theme.error_text, theme.error_bg)
                                            } else if item.suggested.is_some()
                                                && !item.has_change()
                                            {
                                                ("No changes", theme.text_muted, theme.bg_card)
                                            } else {
                                                match item.decision {
                                                    ReviewDecision::Accepted => (
                                                        "Accepted",
                                                        theme.dot_ready,
                                                        theme.diff_ins_bg,
                                                    ),
                                                    ReviewDecision::Rejected => (
                                                        "Rejected",
                                                        theme.text_muted,
                                                        theme.bg_card,
                                                    ),
                                                    ReviewDecision::Pending => {
                                                        if item.suggested.is_some() {
                                                            (
                                                                "Pending review",
                                                                theme.dot_busy,
                                                                theme.bg_card,
                                                            )
                                                        } else {
                                                            (
                                                                "Not reviewed",
                                                                theme.dot_off,
                                                                theme.bg_card,
                                                            )
                                                        }
                                                    }
                                                }
                                            };
                                        egui::Frame::new()
                                            .fill(status_bg)
                                            .stroke(egui::Stroke::new(
                                                1.0_f32,
                                                theme.border_subtle,
                                            ))
                                            .corner_radius(egui::CornerRadius::same(10))
                                            .inner_margin(egui::Margin::symmetric(7, 2))
                                            .show(ui, |ui| {
                                                ui.label(text_semibold(
                                                    status_lbl,
                                                    11.0,
                                                    status_col,
                                                ));
                                            });

                                        if let Some(pct) = item.length_delta_pct {
                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    egui::Frame::new()
                                                        .fill(theme.bg_card)
                                                        .stroke(egui::Stroke::new(
                                                            1.0_f32,
                                                            theme.dot_busy,
                                                        ))
                                                        .corner_radius(egui::CornerRadius::same(4))
                                                        .inner_margin(egui::Margin::symmetric(
                                                            6, 2,
                                                        ))
                                                        .show(ui, |ui| {
                                                            ui.label(text_semibold(
                                                                format!(
                                                                    "Length {pct:+.0}% — review"
                                                                ),
                                                                11.0,
                                                                theme.dot_busy,
                                                            ));
                                                        });
                                                },
                                            );
                                        }
                                    });

                                    if is_editing {
                                        if let Some((_, ref mut draft)) =
                                            self.doc_state.editing_item
                                        {
                                            ui.add(
                                                egui::TextEdit::multiline(draft)
                                                    .desired_width(f32::INFINITY)
                                                    .desired_rows(3)
                                                    .margin(egui::Margin::symmetric(8, 6)),
                                            );
                                            let draft_clone = draft.clone();
                                            ui.horizontal(|ui| {
                                                ui.spacing_mut().item_spacing.x = 6.0;
                                                if primary_button(
                                                    ui,
                                                    theme,
                                                    "Apply & Accept",
                                                    !running,
                                                    egui::vec2(108.0, 24.0),
                                                    11.5,
                                                )
                                                .clicked()
                                                {
                                                    manual_apply = Some((item_idx, draft_clone));
                                                }
                                                if ui
                                                    .add(
                                                        egui::Button::new(text_regular(
                                                            "Cancel",
                                                            11.5,
                                                            theme.text_muted,
                                                        ))
                                                        .fill(egui::Color32::TRANSPARENT)
                                                        .stroke(egui::Stroke::new(
                                                            1.0_f32,
                                                            theme.border_subtle,
                                                        ))
                                                        .corner_radius(egui::CornerRadius::same(5))
                                                        .min_size(egui::vec2(60.0, 24.0)),
                                                    )
                                                    .clicked()
                                                {
                                                    cancel_edit = true;
                                                }
                                            });
                                        }
                                    } else if let Some(err) = item.error.as_deref() {
                                        ui.label(text_semibold(
                                            format!("Error: {err}"),
                                            12.0,
                                            theme.error_text,
                                        ));
                                    } else if item.suggested.is_some() {
                                        if !item.has_change() {
                                            ui.label(text_regular(
                                                "No changes suggested.",
                                                11.5,
                                                theme.text_muted,
                                            ));
                                            ui.label(text_regular(
                                                &item.original,
                                                13.0,
                                                theme.text_primary,
                                            ));
                                            ui.horizontal(|ui| {
                                                if chip_button(
                                                    ui,
                                                    theme,
                                                    "Edit",
                                                    false,
                                                    !running,
                                                    egui::vec2(52.0, 24.0),
                                                    11.5,
                                                )
                                                .clicked()
                                                {
                                                    start_edit =
                                                        Some((item_idx, item.original.clone()));
                                                }
                                            });
                                        } else {
                                            let ops = &item.diff_ops;
                                            if allow_sbs && self.doc_state.side_by_side {
                                                let (orig_job, sug_job) =
                                                    build_side_diff_jobs(ops, theme);
                                                ui.columns(2, |cols| {
                                                    cols[0].label(text_semibold(
                                                        "Original",
                                                        11.5,
                                                        theme.text_muted,
                                                    ));
                                                    cols[0].label(orig_job);
                                                    cols[1].label(text_semibold(
                                                        "Suggested",
                                                        11.5,
                                                        theme.text_muted,
                                                    ));
                                                    cols[1].label(sug_job);
                                                });
                                            } else {
                                                let job = build_inline_diff_job(ops, theme);
                                                ui.label(job);
                                            }

                                            ui.horizontal(|ui| {
                                                ui.spacing_mut().item_spacing.x = 6.0;
                                                if chip_button(
                                                    ui,
                                                    theme,
                                                    "Accept",
                                                    item.decision == ReviewDecision::Accepted,
                                                    !running,
                                                    egui::vec2(68.0, 24.0),
                                                    11.5,
                                                )
                                                .clicked()
                                                {
                                                    item_actions.push((
                                                        item_idx,
                                                        ReviewDecision::Accepted,
                                                    ));
                                                }
                                                if chip_button(
                                                    ui,
                                                    theme,
                                                    "Reject",
                                                    item.decision == ReviewDecision::Rejected,
                                                    !running,
                                                    egui::vec2(64.0, 24.0),
                                                    11.5,
                                                )
                                                .clicked()
                                                {
                                                    item_actions.push((
                                                        item_idx,
                                                        ReviewDecision::Rejected,
                                                    ));
                                                }
                                                if chip_button(
                                                    ui,
                                                    theme,
                                                    "Edit",
                                                    false,
                                                    !running,
                                                    egui::vec2(52.0, 24.0),
                                                    11.5,
                                                )
                                                .clicked()
                                                {
                                                    let initial = item
                                                        .suggested
                                                        .clone()
                                                        .unwrap_or_else(|| item.original.clone());
                                                    start_edit = Some((item_idx, initial));
                                                }
                                            });

                                            let candidates = extract_ignorable_original_words(ops);
                                            if let Some(w) = render_ignore_chips_row(
                                                ui,
                                                theme,
                                                &self.config.ignore_words,
                                                &candidates,
                                            ) {
                                                ignore_word_to_add = Some(w);
                                            }
                                        }
                                    } else {
                                        ui.label(text_regular(
                                            &item.original,
                                            13.0,
                                            theme.text_muted,
                                        ));
                                    }
                                });
                        }

                        if visible_count == 0 && self.doc_state.show_changed_only {
                            egui::Frame::new()
                                .fill(theme.bg_callout)
                                .stroke(egui::Stroke::new(1.0_f32, theme.border_subtle))
                                .corner_radius(egui::CornerRadius::same(6))
                                .inner_margin(egui::Margin::same(10))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        ui.label(text_regular(
                                            format!("No changes in this batch ({hidden_unchanged} unchanged hidden)."),
                                            12.0,
                                            theme.text_muted,
                                        ));
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                if ui
                                                    .add(
                                                        egui::Button::new(text_semibold(
                                                            "Show all",
                                                            11.5,
                                                            theme.text_primary,
                                                        ))
                                                        .fill(theme.btn_sec_bg)
                                                        .stroke(egui::Stroke::new(
                                                            1.0_f32,
                                                            theme.border_med,
                                                        ))
                                                        .corner_radius(egui::CornerRadius::same(5))
                                                        .min_size(egui::vec2(68.0, 22.0)),
                                                    )
                                                    .clicked()
                                                {
                                                    self.doc_state.show_changed_only = false;
                                                }
                                            },
                                        );
                                    });
                                });
                        }

                        if cancel_edit {
                            self.doc_state.editing_item = None;
                        }
                        if let Some((idx, draft)) = manual_apply {
                            if let Some(d) = self.doc_state.doc.as_mut() {
                                d.apply_manual_edit(idx, draft);
                            }
                            self.doc_state.editing_item = None;
                        } else if let Some((idx, initial)) = start_edit {
                            self.doc_state.editing_item = Some((idx, initial));
                        }

                        if let Some(d) = self.doc_state.doc.as_mut() {
                            for (idx, dec) in item_actions {
                                d.items[idx].decision = dec;
                            }
                        }

                        if let Some(word) = ignore_word_to_add {
                            if self.add_single_ignore_word(word.clone()) {
                                self.doc_state.notice =
                                    Some(format!("Added \"{word}\" to Ignore Words."));
                            }
                        }

                        // Save & Save As row
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            if ui
                                .add_enabled(
                                    !running && accepted > 0,
                                    egui::Button::new(text_bold(
                                        "Save (with Backup)",
                                        12.5,
                                        theme.text_primary,
                                    ))
                                    .fill(theme.btn_sec_bg)
                                    .stroke(egui::Stroke::new(1.0_f32, theme.border_med))
                                    .corner_radius(egui::CornerRadius::same(6))
                                    .min_size(egui::vec2(148.0, 30.0)),
                                )
                                .clicked()
                            {
                                let _ = self.perform_save();
                            }

                            let saving_as = self.doc_state.saving_as.load(Ordering::Relaxed);
                            if ui
                                .add_enabled(
                                    !running && !saving_as,
                                    egui::Button::new(text_semibold(
                                        "Save As...",
                                        12.5,
                                        theme.text_primary,
                                    ))
                                    .fill(theme.btn_sec_bg)
                                    .stroke(egui::Stroke::new(1.0_f32, theme.border_med))
                                    .corner_radius(egui::CornerRadius::same(6))
                                    .min_size(egui::vec2(90.0, 30.0)),
                                )
                                .clicked()
                            {
                                if let Some(d) = self.doc_state.doc.as_ref() {
                                    self.doc_state.saving_as.store(true, Ordering::Relaxed);
                                    let guard = FolderPickerGuard {
                                        flag: Arc::clone(&self.doc_state.saving_as),
                                        ctx: ctx.clone(),
                                    };
                                    let slot = Arc::clone(&self.doc_state.save_as_slot);
                                    let doc_gen = self.doc_state.doc_generation;
                                    let init_dir = d.path.parent().map(PathBuf::from);
                                    let stem = d
                                        .path
                                        .file_stem()
                                        .and_then(|s| s.to_str())
                                        .unwrap_or("document");
                                    let ext = d.format.default_extension().to_string();
                                    let default_name = format!("{stem}_fixed.{ext}");
                                    let _ = thread::Builder::new()
                                        .name("doc-save-as".to_string())
                                        .spawn(move || {
                                            let _guard = guard;
                                            if let Some(dest) = save_document_dialog(
                                                init_dir.as_deref(),
                                                &default_name,
                                                &ext,
                                            ) {
                                                *slot.lock().unwrap() = Some((doc_gen, dest));
                                            }
                                        });
                                }
                            }
                        });
                    });
                }

                // 3. Backup Settings Card (collapsible, matching Model Storage Folder row)
                card_frame(theme).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);

                    let folder_tag = if self.doc_state.resolved_backup.is_custom {
                        "Custom folder"
                    } else if self.doc_state.resolved_backup.used_fallback {
                        "App Support fallback"
                    } else {
                        "App Support folder"
                    };

                    ui.horizontal(|ui| {
                        let arrow = if self.doc_state.backup_open {
                            "▾ Backup Settings"
                        } else {
                            "▸ Backup Settings"
                        };
                        if ui
                            .add(
                                egui::Button::new(text_bold(arrow, 15.0, theme.text_primary))
                                    .frame(false),
                            )
                            .clicked()
                        {
                            self.doc_state.backup_open = !self.doc_state.backup_open;
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(text_regular(
                                format!(
                                    "Keep {} · {folder_tag}",
                                    self.config.backup_keep_count
                                ),
                                11.5,
                                theme.text_muted,
                            ));
                        });
                    });

                    if self.doc_state.backup_open {
                        let is_custom_backup = self.config.backup_dir.is_some();
                        ui.horizontal(|ui| {
                            let btn_space = if is_custom_backup { 210.0 } else { 150.0 };
                            let edit_w = (ui.available_width() - btn_space).max(110.0);
                            let dir_resp = ui.add_enabled(
                                !running,
                                egui::TextEdit::singleline(&mut self.doc_state.backup_dir_input)
                                    .desired_width(edit_w)
                                    .hint_text("Folder to save document backups")
                                    .margin(egui::Margin::symmetric(8, 5)),
                            );
                            if dir_resp.lost_focus() {
                                let trimmed = self.doc_state.backup_dir_input.trim().to_string();
                                if trimmed.is_empty() {
                                    self.config.backup_dir = None;
                                    self.doc_state.resolved_backup = resolve_backup_dir(None);
                                    self.doc_state.backup_dir_input = self
                                        .doc_state
                                        .resolved_backup
                                        .path
                                        .to_string_lossy()
                                        .into_owned();
                                    self.save_current_config();
                                } else {
                                    let cand = PathBuf::from(&trimmed);
                                    if cand != self.doc_state.resolved_backup.path {
                                        self.apply_backup_dir(cand);
                                    }
                                }
                            }

                            let browsing =
                                self.doc_state.picking_backup_dir.load(Ordering::Relaxed);
                            if ui
                                .add_enabled(
                                    !running && !browsing,
                                    egui::Button::new(text_semibold(
                                        "Browse...",
                                        12.0,
                                        theme.text_primary,
                                    ))
                                    .fill(theme.btn_sec_bg)
                                    .stroke(egui::Stroke::new(1.0_f32, theme.border_med))
                                    .corner_radius(egui::CornerRadius::same(6))
                                    .min_size(egui::vec2(72.0, 27.0)),
                                )
                                .clicked()
                            {
                                self.doc_state
                                    .picking_backup_dir
                                    .store(true, Ordering::Relaxed);
                                let guard = FolderPickerGuard {
                                    flag: Arc::clone(&self.doc_state.picking_backup_dir),
                                    ctx: ctx.clone(),
                                };
                                let slot = Arc::clone(&self.doc_state.picked_backup_slot);
                                let init_dir = self.doc_state.resolved_backup.path.clone();
                                let _ = thread::Builder::new()
                                    .name("backup-folder-picker".to_string())
                                    .spawn(move || {
                                        let _guard = guard;
                                        if let Some(chosen) = pick_folder_dialog(Some(&init_dir)) {
                                            *slot.lock().unwrap() = Some(chosen);
                                        }
                                    });
                            }

                            if ui
                                .add(
                                    egui::Button::new(text_semibold(
                                        "Open",
                                        11.5,
                                        theme.text_primary,
                                    ))
                                    .fill(theme.btn_sec_bg)
                                    .stroke(egui::Stroke::new(1.0_f32, theme.border_med))
                                    .corner_radius(egui::CornerRadius::same(6))
                                    .min_size(egui::vec2(50.0, 27.0)),
                                )
                                .on_hover_text("Open backup folder")
                                .clicked()
                            {
                                let path = self.doc_state.resolved_backup.path.clone();
                                if let Err(e) =
                                    fs::create_dir_all(&path).map_err(anyhow::Error::from).and_then(
                                        |()| open_folder_in_explorer(&path),
                                    )
                                {
                                    self.doc_state.error = Some(e.to_string());
                                }
                            }

                            if is_custom_backup
                                && ui
                                    .add_enabled(
                                        !running,
                                        egui::Button::new(text_regular(
                                            "Reset",
                                            11.5,
                                            theme.text_muted,
                                        ))
                                        .fill(egui::Color32::TRANSPARENT)
                                        .stroke(egui::Stroke::new(1.0_f32, theme.border_subtle))
                                        .corner_radius(egui::CornerRadius::same(6))
                                        .min_size(egui::vec2(50.0, 27.0)),
                                    )
                                    .clicked()
                            {
                                self.config.backup_dir = None;
                                self.doc_state.resolved_backup = resolve_backup_dir(None);
                                self.doc_state.backup_dir_input = self
                                    .doc_state
                                    .resolved_backup
                                    .path
                                    .to_string_lossy()
                                    .into_owned();
                                self.save_current_config();
                            }
                        });

                        ui.horizontal(|ui| {
                            ui.label(text_semibold(
                                "Keep last backups",
                                13.0,
                                theme.text_primary,
                            ));
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                if ui
                                    .add_enabled(
                                        !running && self.config.backup_keep_count < 500,
                                        egui::Button::new(text_bold(
                                            "+",
                                            13.0,
                                            theme.text_primary,
                                        ))
                                        .fill(theme.btn_sec_bg)
                                        .stroke(egui::Stroke::new(1.0_f32, theme.border_med))
                                        .corner_radius(egui::CornerRadius::same(5))
                                        .min_size(egui::vec2(28.0, 24.0)),
                                    )
                                    .clicked()
                                {
                                    self.config.backup_keep_count =
                                        (self.config.backup_keep_count + 1).min(500);
                                    self.save_current_config();
                                }

                                ui.label(text_bold(
                                    format!("{}", self.config.backup_keep_count),
                                    13.0,
                                    theme.text_primary,
                                ));

                                if ui
                                    .add_enabled(
                                        !running && self.config.backup_keep_count > 1,
                                        egui::Button::new(text_bold(
                                            "-",
                                            13.0,
                                            theme.text_primary,
                                        ))
                                        .fill(theme.btn_sec_bg)
                                        .stroke(egui::Stroke::new(1.0_f32, theme.border_med))
                                        .corner_radius(egui::CornerRadius::same(5))
                                        .min_size(egui::vec2(28.0, 24.0)),
                                    )
                                    .clicked()
                                {
                                    self.config.backup_keep_count =
                                        self.config.backup_keep_count.saturating_sub(1).max(1);
                                    self.save_current_config();
                                }
                            });
                        });
                    }
                });
            });
    }

    fn sync_ignore_words(&mut self) {
        self.config.ignore_words =
            normalize_ignore_words(std::mem::take(&mut self.config.ignore_words));
        self.llm.set_ignore_words(self.config.ignore_words.clone());
        self.save_current_config();
    }

    fn add_single_ignore_word(&mut self, word: String) -> bool {
        let trimmed = word.trim();
        if trimmed.is_empty() {
            return false;
        }
        let entry = IgnoreWordEntry {
            word: trimmed.to_string(),
            match_case: false,
            ignore_word_boundary: false,
        };
        if self
            .config
            .ignore_words
            .iter()
            .any(|existing| ignore_word_collides(existing, &entry))
        {
            return false;
        }
        self.config.ignore_words.push(entry);
        self.sync_ignore_words();
        true
    }

    fn try_add_ignore_words(&mut self) {
        let candidates = parse_ignore_words_input(&self.ignore_state.word_input);

        if candidates.is_empty() {
            self.ignore_state.notice = Some(("Enter a word or phrase first.".to_string(), true));
            return;
        }

        let mut added = 0usize;
        let mut skipped = 0usize;
        for word in candidates {
            let entry = IgnoreWordEntry {
                word,
                match_case: self.ignore_state.match_case,
                ignore_word_boundary: self.ignore_state.ignore_word_boundary,
            };
            if self
                .config
                .ignore_words
                .iter()
                .any(|existing| ignore_word_collides(existing, &entry))
            {
                skipped += 1;
            } else {
                self.config.ignore_words.push(entry);
                added += 1;
            }
        }

        self.ignore_state.confirm_clear_all = false;
        if added > 0 {
            self.ignore_state.word_input.clear();
            self.sync_ignore_words();
            let msg = if added == 1 && skipped == 0 {
                "Added 1 word to Ignore Words.".to_string()
            } else if skipped == 0 {
                format!("Added {added} words to Ignore Words.")
            } else {
                format!("Added {added}, skipped {skipped} duplicate(s).")
            };
            self.ignore_state.notice = Some((msg, false));
        } else {
            self.ignore_state.notice =
                Some(("Already in Ignore Words with matching options.".to_string(), true));
        }
    }

    fn render_ignore_words_tab(&mut self, ui: &mut egui::Ui, theme: &ThemeColors) {
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = egui::vec2(8.0, 10.0);

                // 1. Add Word Card
                card_frame(theme).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);

                    let total_words = self.config.ignore_words.len();
                    ui.horizontal(|ui| {
                        ui.label(heading_with_subtitle(
                            "Ignore Words",
                            "(Live Fix & Review Docs)",
                            15.0,
                            12.0,
                            theme,
                        ));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let count_label = if total_words == 1 {
                                "1 word".to_string()
                            } else {
                                format!("{total_words} words")
                            };
                            ui.label(text_regular(count_label, 11.5, theme.text_muted));
                        });
                    });

                    ui.label(text_regular(
                        "Words or phrases added here stay untouched and will not be corrected or replaced.",
                        12.0,
                        theme.text_muted,
                    ));

                    let mut submitted_enter = false;
                    let mut add_clicked = false;
                    ui.horizontal(|ui| {
                        let edit_w = (ui.available_width() - 82.0).max(120.0);
                        let resp = ui.add(
                            egui::TextEdit::singleline(&mut self.ignore_state.word_input)
                                .desired_width(edit_w)
                                .hint_text("Enter words or phrases (comma or line separated)")
                                .margin(egui::Margin::symmetric(8, 6)),
                        );
                        if resp.changed() {
                            self.ignore_state.notice = None;
                            self.ignore_state.confirm_clear_all = false;
                        }
                        if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                            submitted_enter = true;
                        }

                        let can_add = !self.ignore_state.word_input.trim().is_empty();
                        if primary_button(
                            ui,
                            theme,
                            "Add",
                            can_add,
                            egui::vec2(74.0, 28.0),
                            12.5,
                        )
                        .clicked()
                        {
                            add_clicked = true;
                        }
                    });

                    if submitted_enter || add_clicked {
                        self.try_add_ignore_words();
                    }

                    ui.horizontal(|ui| {
                        ui.checkbox(
                            &mut self.ignore_state.match_case,
                            text_semibold("Match Case", 12.5, theme.text_primary),
                        )
                        .on_hover_text(
                            "Only ignore when capitalization matches exactly (e.g. keep \"US\" without ignoring \"us\")",
                        );

                        ui.add_space(12.0);

                        ui.checkbox(
                            &mut self.ignore_state.ignore_word_boundary,
                            text_semibold("Ignore Word Boundary", 12.5, theme.text_primary),
                        )
                        .on_hover_text(
                            "Also protect longer words containing this text (e.g. \"corpa\" also protects \"megacorpa\" and \"corpas\")",
                        );
                    });

                    if let Some((msg, is_warn)) = self.ignore_state.notice.as_ref() {
                        let col = if *is_warn {
                            theme.dot_busy
                        } else {
                            theme.text_muted
                        };
                        ui.label(text_regular(msg, 11.5, col));
                    }
                });

                // 2. Saved Words Card
                card_frame(theme).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);

                    let mut do_clear_all = false;
                    ui.horizontal(|ui| {
                        ui.label(text_bold("Saved Words", 15.0, theme.text_primary));
                        if !self.config.ignore_words.is_empty() {
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    if self.ignore_state.confirm_clear_all {
                                        if ui
                                            .add(
                                                egui::Button::new(text_semibold(
                                                    "Confirm Clear?",
                                                    11.5,
                                                    theme.error_text,
                                                ))
                                                .fill(theme.error_bg)
                                                .stroke(egui::Stroke::new(
                                                    1.0_f32,
                                                    theme.error_border,
                                                ))
                                                .corner_radius(egui::CornerRadius::same(5))
                                                .min_size(egui::vec2(100.0, 24.0)),
                                            )
                                            .clicked()
                                        {
                                            do_clear_all = true;
                                        }
                                        if ui
                                            .add(
                                                egui::Button::new(text_regular(
                                                    "Cancel",
                                                    11.5,
                                                    theme.text_muted,
                                                ))
                                                .fill(egui::Color32::TRANSPARENT)
                                                .stroke(egui::Stroke::new(
                                                    1.0_f32,
                                                    theme.border_subtle,
                                                ))
                                                .corner_radius(egui::CornerRadius::same(5))
                                                .min_size(egui::vec2(54.0, 24.0)),
                                            )
                                            .clicked()
                                        {
                                            self.ignore_state.confirm_clear_all = false;
                                        }
                                    } else if ui
                                        .add(
                                            egui::Button::new(text_regular(
                                                "Clear All",
                                                11.5,
                                                theme.text_muted,
                                            ))
                                            .fill(egui::Color32::TRANSPARENT)
                                            .stroke(egui::Stroke::new(
                                                1.0_f32,
                                                theme.border_subtle,
                                            ))
                                            .corner_radius(egui::CornerRadius::same(5))
                                            .min_size(egui::vec2(66.0, 24.0)),
                                        )
                                        .clicked()
                                    {
                                        self.ignore_state.confirm_clear_all = true;
                                    }
                                },
                            );
                        }
                    });

                    if do_clear_all {
                        self.config.ignore_words.clear();
                        self.ignore_state.search_filter.clear();
                        self.ignore_state.confirm_clear_all = false;
                        self.ignore_state.notice =
                            Some(("Cleared all ignored words.".to_string(), false));
                        self.sync_ignore_words();
                    }

                    if self.config.ignore_words.len() >= 8 {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.ignore_state.search_filter)
                                .desired_width(f32::INFINITY)
                                .hint_text("Filter saved words...")
                                .margin(egui::Margin::symmetric(8, 5)),
                        );
                    } else if !self.ignore_state.search_filter.is_empty() {
                        self.ignore_state.search_filter.clear();
                    }

                    if self.config.ignore_words.is_empty() {
                        egui::Frame::new()
                            .fill(theme.bg_callout)
                            .stroke(egui::Stroke::new(1.0_f32, theme.border_subtle))
                            .corner_radius(egui::CornerRadius::same(8))
                            .inner_margin(egui::Margin::same(10))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(text_regular(
                                    "No ignored words yet. Add usernames, slang, or custom terms above to keep them unchanged.",
                                    12.0,
                                    theme.text_muted,
                                ));
                            });
                    } else {
                        enum RowAction {
                            ToggleCase(usize),
                            ToggleBoundary(usize),
                            Remove(usize),
                        }
                        let filter_lower = self.ignore_state.search_filter.trim().to_lowercase();
                        let mut row_action: Option<RowAction> = None;
                        let mut shown = 0usize;

                        for (idx, entry) in self.config.ignore_words.iter().enumerate() {
                            if !filter_lower.is_empty()
                                && !entry.word.to_lowercase().contains(&filter_lower)
                            {
                                continue;
                            }
                            if shown > 0 {
                                hairline_divider(ui, theme);
                            }
                            shown += 1;

                            let row_w = ui.available_width();
                            ui.allocate_ui_with_layout(
                                egui::vec2(row_w, 28.0),
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    if ui
                                        .add(
                                            egui::Button::new(text_semibold(
                                                "×",
                                                12.5,
                                                theme.text_muted,
                                            ))
                                            .fill(egui::Color32::TRANSPARENT)
                                            .stroke(egui::Stroke::new(
                                                1.0_f32,
                                                theme.border_subtle,
                                            ))
                                            .corner_radius(egui::CornerRadius::same(5))
                                            .min_size(egui::vec2(26.0, 24.0)),
                                        )
                                        .on_hover_text("Remove")
                                        .clicked()
                                    {
                                        row_action = Some(RowAction::Remove(idx));
                                    }

                                    if chip_button(
                                        ui,
                                        theme,
                                        "Ignore Boundary",
                                        entry.ignore_word_boundary,
                                        true,
                                        egui::vec2(104.0, 24.0),
                                        11.0,
                                    )
                                    .on_hover_text(
                                        "Ignore Word Boundary: also match inside longer words",
                                    )
                                    .clicked()
                                    {
                                        row_action = Some(RowAction::ToggleBoundary(idx));
                                    }

                                    if chip_button(
                                        ui,
                                        theme,
                                        "Match Case",
                                        entry.match_case,
                                        true,
                                        egui::vec2(78.0, 24.0),
                                        11.0,
                                    )
                                    .on_hover_text(
                                        "Match Case: require exact capitalization",
                                    )
                                    .clicked()
                                    {
                                        row_action = Some(RowAction::ToggleCase(idx));
                                    }

                                    let rem_w = ui.available_width().max(40.0);
                                    ui.allocate_ui_with_layout(
                                        egui::vec2(rem_w, 26.0),
                                        egui::Layout::left_to_right(egui::Align::Center),
                                        |ui| {
                                            ui.add(
                                                egui::Label::new(text_semibold(
                                                    &entry.word,
                                                    13.0,
                                                    theme.text_primary,
                                                ))
                                                .truncate(),
                                            )
                                            .on_hover_text(&entry.word);
                                        },
                                    );
                                },
                            );
                        }

                        if shown == 0 {
                            ui.label(text_regular(
                                "No saved words match your filter.",
                                12.0,
                                theme.text_muted,
                            ));
                        }

                        if let Some(action) = row_action {
                            self.ignore_state.confirm_clear_all = false;
                            match action {
                                RowAction::ToggleCase(idx) => {
                                    let mut candidate = self.config.ignore_words[idx].clone();
                                    candidate.match_case = !candidate.match_case;
                                    let collides = self
                                        .config
                                        .ignore_words
                                        .iter()
                                        .enumerate()
                                        .any(|(j, other)| {
                                            j != idx && ignore_word_collides(other, &candidate)
                                        });
                                    if collides {
                                        self.ignore_state.notice = Some((
                                            "Another entry already exists with those options."
                                                .to_string(),
                                            true,
                                        ));
                                    } else {
                                        self.config.ignore_words[idx] = candidate;
                                        self.ignore_state.notice = None;
                                        self.sync_ignore_words();
                                    }
                                }
                                RowAction::ToggleBoundary(idx) => {
                                    self.config.ignore_words[idx].ignore_word_boundary =
                                        !self.config.ignore_words[idx].ignore_word_boundary;
                                    self.ignore_state.notice = None;
                                    self.sync_ignore_words();
                                }
                                RowAction::Remove(idx) => {
                                    self.config.ignore_words.remove(idx);
                                    self.ignore_state.notice = None;
                                    self.sync_ignore_words();
                                }
                            }
                        }
                    }
                });
            });
    }
    fn close_settings(&mut self) {
        self.settings_open = false;
        self.ignore_state.confirm_clear_all = false;
        self.confirm_delete_model = None;
        if self.recording_hotkey.is_some() {
            self.recording_hotkey = None;
            self.shared_recording.store(false, Ordering::Relaxed);
            self.hotkey_hint = None;
        }
    }

    fn open_settings(&mut self, tab: SettingsTab) {
        self.settings_tab = tab;
        self.settings_open = true;
    }

    fn trigger_turn_on(&mut self) {
        let url = self.url_input.clone();
        if let Ok(norm) = normalize_model_url(&url) {
            self.url_input = norm.clone();
            self.config.model_url = norm.clone();
            *self.shared_url.lock().unwrap() = norm;
            self.save_current_config();
        } else {
            self.flush_dirty_config(true);
        }
        let dir = self.current_storage_dir();
        let _ = self.ctrl_tx.send(CtrlCmd::TurnOn(
            self.url_input.clone(),
            dir,
            self.config.compute_mode,
        ));
    }

    fn render_error_banner(&self, ui: &mut egui::Ui, theme: &ThemeColors, err_msg: &str) {
        egui::Frame::new()
            .fill(theme.error_bg)
            .stroke(egui::Stroke::new(1.0_f32, theme.error_border))
            .corner_radius(egui::CornerRadius::same(6))
            .inner_margin(egui::Margin::symmetric(8, 6))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(text_semibold(err_msg, 12.0, theme.error_text));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("×").clicked() {
                            self.state.lock().unwrap().error = None;
                        }
                    });
                });
            });
    }

    #[allow(clippy::too_many_arguments)]
    fn render_last_fix_diff_card(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        theme: &ThemeColors,
        history: &VecDeque<LastFixDiff>,
        is_on: bool,
        is_standby: bool,
        cached_model: bool,
    ) -> bool {
        let mut cleared_history = false;
        let total_hist = history.len();
        if total_hist > 0 {
            self.history_index = self.history_index.min(total_hist - 1);
        } else {
            self.history_index = 0;
        }
        let last_fix = history.get(self.history_index);

        let avail_outer = (ui.available_height() - 30.0).max(0.0);
        let card_inner_min = (avail_outer - 26.0).max(44.0);
        card_frame(theme).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.set_min_height(card_inner_min);
            ui.spacing_mut().item_spacing = egui::vec2(8.0, 6.0);

            let active_copy = self
                .last_fix_copied
                .filter(|(_, at)| at.elapsed() < Duration::from_millis(1200))
                .map(|(tag, _)| tag);
            if active_copy.is_some() {
                ctx.request_repaint_after(Duration::from_millis(200));
            }

            ui.horizontal(|ui| {
                ui.label(text_bold("Last Fix Diff", 14.5, theme.text_primary));
                if total_hist > 1 {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    if ui
                        .add_enabled(
                            self.history_index > 0,
                            egui::Button::new(text_semibold("‹", 12.0, theme.text_primary))
                                .fill(theme.btn_sec_bg)
                                .stroke(egui::Stroke::new(1.0_f32, theme.border_subtle))
                                .corner_radius(egui::CornerRadius::same(4))
                                .min_size(egui::vec2(20.0, 20.0)),
                        )
                        .on_hover_text("Newer fix")
                        .clicked()
                    {
                        self.history_index = self.history_index.saturating_sub(1);
                        self.last_fix_copied = None;
                    }
                    ui.label(text_regular(
                        format!("{}/{}", self.history_index + 1, total_hist),
                        11.5,
                        theme.text_muted,
                    ));
                    if ui
                        .add_enabled(
                            self.history_index + 1 < total_hist,
                            egui::Button::new(text_semibold("›", 12.0, theme.text_primary))
                                .fill(theme.btn_sec_bg)
                                .stroke(egui::Stroke::new(1.0_f32, theme.border_subtle))
                                .corner_radius(egui::CornerRadius::same(4))
                                .min_size(egui::vec2(20.0, 20.0)),
                        )
                        .on_hover_text("Older fix")
                        .clicked()
                    {
                        self.history_index = (self.history_index + 1).min(total_hist - 1);
                        self.last_fix_copied = None;
                    }
                }
                if let Some(lf) = last_fix {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if ui
                            .add(
                                egui::Button::new(text_regular("Clear", 11.5, theme.text_muted))
                                    .frame(false),
                            )
                            .clicked()
                        {
                            self.state.lock().unwrap().clear_fix_history();
                            self.history_index = 0;
                            self.last_fix_copied = None;
                            cleared_history = true;
                        }

                        let fixed_lbl = if active_copy == Some("fixed") {
                            "Copied!"
                        } else {
                            "Copy fixed"
                        };
                        if ui
                            .add(
                                egui::Button::new(text_semibold(
                                    fixed_lbl,
                                    11.0,
                                    theme.text_primary,
                                ))
                                .fill(theme.btn_sec_bg)
                                .stroke(egui::Stroke::new(1.0_f32, theme.border_med))
                                .corner_radius(egui::CornerRadius::same(6))
                                .min_size(egui::vec2(72.0, 22.0)),
                            )
                            .clicked()
                        {
                            ctx.copy_text(lf.fixed.clone());
                            self.last_fix_copied = Some(("fixed", Instant::now()));
                        }

                        let orig_lbl = if active_copy == Some("orig") {
                            "Copied!"
                        } else {
                            "Copy original"
                        };
                        if ui
                            .add(
                                egui::Button::new(text_semibold(
                                    orig_lbl,
                                    11.0,
                                    theme.text_primary,
                                ))
                                .fill(theme.btn_sec_bg)
                                .stroke(egui::Stroke::new(1.0_f32, theme.border_med))
                                .corner_radius(egui::CornerRadius::same(6))
                                .min_size(egui::vec2(86.0, 22.0)),
                            )
                            .clicked()
                        {
                            ctx.copy_text(lf.original.clone());
                            self.last_fix_copied = Some(("orig", Instant::now()));
                        }
                    });
                }
            });

            if let Some(lf) = last_fix {
                let fix_lbl = if lf.is_rewrite {
                    "Rewritten".to_string()
                } else if lf.change_count == 1 {
                    "1 fix".to_string()
                } else {
                    format!("{} fixes", lf.change_count)
                };
                let secs = (lf.elapsed_ms as f64) / 1000.0;
                let summary = if lf.total_paragraphs > 1 {
                    format!(
                        "{fix_lbl} · {}/{} paragraphs · {secs:.2}s · Cmd+Z to undo",
                        lf.paragraphs.len(),
                        lf.total_paragraphs
                    )
                } else {
                    format!("{fix_lbl} · {secs:.2}s · Cmd+Z to undo")
                };
                ui.label(text_regular(summary, 11.5, theme.text_muted));
            }

            hairline_divider(ui, theme);

            let mut ignore_word_to_add: Option<String> = None;
            let scroll_h = ui.available_height().max(26.0);
            ui.allocate_ui(egui::vec2(ui.available_width(), scroll_h), |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("last_fix_diff_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 6.0;
                        if let Some(lf) = last_fix {
                            for (para_num, ops, _) in &lf.paragraphs {
                                egui::Frame::new()
                                    .fill(theme.bg_callout)
                                    .stroke(egui::Stroke::new(1.0_f32, theme.border_subtle))
                                    .corner_radius(egui::CornerRadius::same(7))
                                    .inner_margin(egui::Margin::same(9))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.spacing_mut().item_spacing.y = 4.0;
                                        if lf.total_paragraphs > 1 {
                                            ui.label(text_semibold(
                                                format!(
                                                    "Paragraph {para_num} of {}",
                                                    lf.total_paragraphs
                                                ),
                                                11.0,
                                                theme.text_muted,
                                            ));
                                        }
                                        ui.label(build_inline_diff_job(ops, theme));
                                    });
                            }
                            let all_ops: Vec<DiffOp> = lf
                                .paragraphs
                                .iter()
                                .flat_map(|(_, ops, _)| ops.iter().cloned())
                                .collect();
                            let candidates = extract_ignorable_original_words(&all_ops);
                            ignore_word_to_add = render_ignore_chips_row(
                                ui,
                                theme,
                                &self.config.ignore_words,
                                &candidates,
                            );
                        } else {
                            let hint = if is_on {
                                if let Some(hk) = self.config.hotkey {
                                    format!(
                                        "Press {} in any app to fix your text — your full word diff will appear here.",
                                        hk.display_label()
                                    )
                                } else if let Some(rw) = self.config.rewrite_hotkey {
                                    format!(
                                        "Fix hotkey is unbound. Press {} to rewrite text, or set a Fix hotkey in Settings → Hotkeys.",
                                        rw.display_label()
                                    )
                                } else {
                                    "Fix hotkey is unbound. Set one in Settings → Hotkeys, or use the Review Docs tab.".to_string()
                                }
                            } else if is_standby {
                                if let Some(hk) = self.config.hotkey {
                                    format!(
                                        "Model is in standby (RAM/VRAM free). Press {} in any app to wake and fix automatically.",
                                        hk.display_label()
                                    )
                                } else if let Some(rw) = self.config.rewrite_hotkey {
                                    format!(
                                        "Model is in standby (RAM/VRAM free). Press {} to wake and rewrite, or set a Fix hotkey in Settings → Hotkeys.",
                                        rw.display_label()
                                    )
                                } else {
                                    "Model is in standby (RAM/VRAM free) with Fix hotkey unbound. Click Turn On above or set a hotkey in Settings → Hotkeys.".to_string()
                                }
                            } else if cached_model {
                                if let Some(hk) = self.config.hotkey {
                                    format!(
                                        "Click Turn On above (or Off in the header) to load the model, then press {} in any app.",
                                        hk.display_label()
                                    )
                                } else if let Some(rw) = self.config.rewrite_hotkey {
                                    format!(
                                        "Click Turn On above (or Off in the header) to load the model, then press {} to rewrite — or set a Fix hotkey in Settings → Hotkeys.",
                                        rw.display_label()
                                    )
                                } else {
                                    "Click Turn On above (or Off in the header) to load the model, then use Review Docs or set a Fix hotkey in Settings → Hotkeys.".to_string()
                                }
                            } else {
                                "Download a model above to start fixing text — your word diff will appear here.".to_string()
                            };
                            ui.add_space(6.0);
                            ui.label(text_regular(hint, 12.0, theme.text_muted));
                        }
                    });
            });

            if let Some(word) = ignore_word_to_add {
                if self.add_single_ignore_word(word.clone()) {
                    self.state.lock().unwrap().notice =
                        format!("Added \"{word}\" to Ignore Words");
                }
            }
        });
        cleared_history
    }

    #[allow(clippy::too_many_arguments)]
    fn render_settings_general(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        theme: &ThemeColors,
        phase: &AppPhase,
        error: Option<&str>,
        cached_size: Option<u64>,
        part_size: Option<u64>,
        doc_busy: bool,
    ) {
        // 1. Model Power & Memory Card
        card_frame(theme).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);
            section_overline(ui, theme, "MODEL MEMORY");

            match phase {
                AppPhase::Off => {
                    let switch_label = if cached_size.is_some() {
                        "Load Model & Turn On"
                    } else if part_size.is_some() {
                        "Resume Download & Load"
                    } else {
                        "Download Model & Load"
                    };
                    if power_switch_row(ui, theme, switch_label, false, true, false).clicked() {
                        self.trigger_turn_on();
                    }
                }
                AppPhase::Downloading { .. } => {
                    let _ = power_switch_row(ui, theme, "Downloading model...", false, false, true);
                }
                AppPhase::Loading => {
                    let _ = power_switch_row(ui, theme, "Loading model...", true, false, true);
                }
                AppPhase::On { backend_desc } => {
                    let label = if doc_busy {
                        "Unload Model (Review Docs active)".to_string()
                    } else {
                        format!("Loaded on {backend_desc} (click to unload)")
                    };
                    if power_switch_row(ui, theme, &label, true, !doc_busy, false).clicked() {
                        let _ = self.ctrl_tx.send(CtrlCmd::TurnOff);
                    }
                }
                AppPhase::Fixing { .. } => {
                    let _ = power_switch_row(ui, theme, "Fixing text...", true, false, true);
                }
                AppPhase::Standby => {
                    if power_switch_row(
                        ui,
                        theme,
                        "Standby · RAM/VRAM free (click to load)",
                        false,
                        true,
                        false,
                    )
                    .clicked()
                    {
                        self.trigger_turn_on();
                    }
                    if ui
                        .add(
                            egui::Button::new(text_regular(
                                "Turn Off completely (disable hotkeys)",
                                11.5,
                                theme.text_muted,
                            ))
                            .frame(false),
                        )
                        .clicked()
                    {
                        let _ = self.ctrl_tx.send(CtrlCmd::TurnOff);
                    }
                }
                AppPhase::Unloading => {
                    let _ = power_switch_row(ui, theme, "Unloading model...", false, false, true);
                }
            }

            let flavor = match phase {
                AppPhase::On { backend_desc } => format!(
                    "Model is loaded in {backend_desc} memory for instant fixes. Turning off unloads the model and frees RAM/VRAM immediately."
                ),
                AppPhase::Standby => {
                    "Model was unloaded while idle to save RAM/VRAM. Your hotkeys stay active and will reload the model automatically."
                        .to_string()
                }
                AppPhase::Off if cached_size.is_some() => {
                    "Model is currently unloaded (RAM/VRAM free). Turn on to load it into memory, or click the Off pill in the header."
                        .to_string()
                }
                _ => "Loads the local AI model into RAM/VRAM when on, and unloads it to free memory when off."
                    .to_string(),
            };
            ui.label(text_regular(flavor, 11.5, theme.text_muted));

            if ui
                .checkbox(
                    &mut self.config.auto_load_on_launch,
                    text_regular("Auto-load model on launch", 12.5, theme.text_primary),
                )
                .on_hover_text("Automatically load the cached model when the app opens")
                .changed()
            {
                self.save_current_config();
            }

            ui.horizontal(|ui| {
                ui.label(text_regular("Idle auto-unload:", 12.5, theme.text_muted));
                let mut changed = false;
                let combo_resp = egui::ComboBox::from_id_salt("idle_unload_minutes")
                    .width(110.0)
                    .selected_text(text_regular(
                        format_idle_unload_label(self.config.idle_unload_minutes),
                        12.0,
                        theme.text_primary,
                    ))
                    .show_ui(ui, |ui| {
                        for &mins in IDLE_UNLOAD_OPTIONS {
                            if ui
                                .selectable_value(
                                    &mut self.config.idle_unload_minutes,
                                    mins,
                                    format_idle_unload_label(mins),
                                )
                                .changed()
                            {
                                changed = true;
                            }
                        }
                    });
                combo_resp.response.on_hover_text(
                    "Automatically enter Standby and free RAM/VRAM after inactivity. Pressing your hotkey wakes and reloads the model automatically.",
                );
                if changed {
                    self.shared_idle_unload_minutes
                        .store(self.config.idle_unload_minutes, Ordering::Relaxed);
                    let _ = self
                        .ctrl_tx
                        .send(CtrlCmd::UpdateIdleUnload(self.config.idle_unload_minutes));
                    self.save_current_config();
                }
            });
            if let Some(err_msg) = error {
                self.render_error_banner(ui, theme, err_msg);
            }
        });

        // 2. Floating Diff Popup Card
        card_frame(theme).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);
            section_overline(ui, theme, "FLOATING DIFF POPUP");

            if ui
                .checkbox(
                    &mut self.config.show_diff_popup,
                    text_regular(
                        "Show floating word-diff popup after Live Fix",
                        12.5,
                        theme.text_primary,
                    ),
                )
                .on_hover_text(
                    "Show a non-activating word-diff popup near your cursor after Live Fix (auto-dismisses when you type, press Esc, click away, or switch windows)",
                )
                .changed()
            {
                self.shared_show_diff_popup
                    .store(self.config.show_diff_popup, Ordering::Relaxed);
                self.save_current_config();
            }

            ui.add_enabled_ui(self.config.show_diff_popup, |ui| {
                ui.horizontal(|ui| {
                    ui.label(text_regular("Auto-dismiss timer:", 12.5, theme.text_muted));
                    let mut changed = false;
                    let combo_resp = egui::ComboBox::from_id_salt("diff_popup_dismiss")
                        .width(120.0)
                        .selected_text(text_regular(
                            self.config.diff_popup_dismiss.label(),
                            12.0,
                            theme.text_primary,
                        ))
                        .show_ui(ui, |ui| {
                            for &opt in DIFF_POPUP_DISMISS_OPTIONS {
                                if ui
                                    .selectable_value(
                                        &mut self.config.diff_popup_dismiss,
                                        opt,
                                        opt.label(),
                                    )
                                    .changed()
                                {
                                    changed = true;
                                }
                            }
                        });
                    combo_resp.response.on_hover_text(
                        "How long before the floating diff popup closes on its own. Choose Never to keep it open until you type, press Esc, click outside, or switch windows.",
                    );
                    if changed {
                        self.shared_diff_popup_dismiss.store(
                            self.config.diff_popup_dismiss.encode_u32(),
                            Ordering::Relaxed,
                        );
                        self.save_current_config();
                    }
                });
            });
        });

        // 3. Window & Notifications Card
        card_frame(theme).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);
            section_overline(ui, theme, "WINDOW & NOTIFICATIONS");

            if ui
                .checkbox(
                    &mut self.config.minimize_to_tray_on_close,
                    text_regular("Keep in menu bar on close", 12.5, theme.text_primary),
                )
                .changed()
            {
                self.save_current_config();
            }

            if ui
                .checkbox(
                    &mut self.config.start_minimized,
                    text_regular("Start minimized to menu bar", 12.5, theme.text_primary),
                )
                .on_hover_text("Hide the main window into the menu bar when launched")
                .changed()
            {
                self.save_current_config();
            }

            if ui
                .checkbox(
                    &mut self.config.launch_at_login,
                    text_regular("Launch at login", 12.5, theme.text_primary),
                )
                .on_hover_text("Start LLM Grammarly automatically when you sign in to macOS")
                .changed()
            {
                let target = self.config.launch_at_login;
                if let Err(err) = set_launch_at_login(target) {
                    self.config.launch_at_login = !target;
                    self.state.lock().unwrap().error = Some(err.to_string());
                } else {
                    self.save_current_config();
                }
            }

            if ui
                .checkbox(
                    &mut self.config.show_notifications,
                    text_regular("Notifications", 12.5, theme.text_primary),
                )
                .on_hover_text(
                    "Show macOS notifications when On/Off changes",
                )
                .changed()
            {
                self.shared_show_notifications
                    .store(self.config.show_notifications, Ordering::Relaxed);
                self.save_current_config();
            }
        });

        // 4. Updates Card
        card_frame(theme).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);
            section_overline(ui, theme, "UPDATES");

            let busy_checking = matches!(
                self.update_state.phase,
                UpdatePhase::Checking | UpdatePhase::Downloading { .. }
            );
            ui.horizontal(|ui| {
                ui.label(text_regular(
                    format!("Current version: v{}", env!("CARGO_PKG_VERSION")),
                    12.5,
                    theme.text_primary,
                ));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let check_lbl = if matches!(self.update_state.phase, UpdatePhase::Checking) {
                        "Checking..."
                    } else {
                        "Check for Updates"
                    };
                    if ui
                        .add_enabled(
                            !busy_checking,
                            egui::Button::new(text_semibold(
                                check_lbl,
                                12.0,
                                theme.text_primary,
                            ))
                            .fill(theme.btn_sec_bg)
                            .stroke(egui::Stroke::new(1.0_f32, theme.border_med))
                            .corner_radius(egui::CornerRadius::same(6))
                            .min_size(egui::vec2(130.0, 27.0)),
                        )
                        .clicked()
                    {
                        self.start_update_check(ctx);
                    }
                });
            });

            let mut download_now: Option<ReleaseInfo> = None;
            let mut open_notes_url: Option<String> = None;
            let mut open_folder_path: Option<PathBuf> = None;
            let mut cancel_now = false;

            match &self.update_state.phase {
                UpdatePhase::Idle => {
                    ui.label(text_regular(
                        "Checks GitHub Releases only when you click Check for Updates.",
                        11.5,
                        theme.text_muted,
                    ));
                }
                UpdatePhase::Checking => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(text_regular(
                            "Checking GitHub Releases...",
                            12.0,
                            theme.text_muted,
                        ));
                    });
                }
                UpdatePhase::UpToDate { checked_version } => {
                    ui.label(text_semibold(
                        format!("You're up to date (v{checked_version})."),
                        12.0,
                        theme.dot_ready,
                    ));
                }
                UpdatePhase::Available(info) => {
                    egui::Frame::new()
                        .fill(theme.bg_callout)
                        .stroke(egui::Stroke::new(1.0_f32, theme.border_subtle))
                        .corner_radius(egui::CornerRadius::same(6))
                        .inner_margin(egui::Margin::same(10))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.spacing_mut().item_spacing.y = 6.0;
                            let size_note = info
                                .asset_size
                                .map(|sz| format!(" · {}", format_bytes(sz)))
                                .unwrap_or_default();
                            ui.label(text_semibold(
                                format!("Update available: v{}{size_note}", info.version),
                                12.5,
                                theme.text_primary,
                            ));
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                if primary_button(
                                    ui,
                                    theme,
                                    &format!("Download v{}", info.version),
                                    true,
                                    egui::vec2(132.0, 27.0),
                                    12.0,
                                )
                                .clicked()
                                {
                                    download_now = Some(info.clone());
                                }
                                if ui
                                    .add(
                                        egui::Button::new(text_semibold(
                                            "Release Notes",
                                            11.5,
                                            theme.text_primary,
                                        ))
                                        .fill(theme.btn_sec_bg)
                                        .stroke(egui::Stroke::new(1.0_f32, theme.border_med))
                                        .corner_radius(egui::CornerRadius::same(6))
                                        .min_size(egui::vec2(104.0, 27.0)),
                                    )
                                    .clicked()
                                {
                                    open_notes_url = Some(info.release_url.clone());
                                }
                            });
                        });
                }
                UpdatePhase::Downloading {
                    info,
                    downloaded,
                    total,
                    speed_bps,
                } => {
                    let dl = *downloaded;
                    let (frac, pct_text) = if let Some(tot) = total.filter(|&t| t > 0) {
                        let f = (dl as f64 / tot as f64).clamp(0.0, 1.0) as f32;
                        (
                            f,
                            format!(
                                "Downloading v{} — {:.0}% ({} / {}) · {}",
                                info.version,
                                f * 100.0,
                                format_bytes(dl),
                                format_bytes(tot),
                                format_speed(*speed_bps),
                            ),
                        )
                    } else {
                        (
                            0.0,
                            format!(
                                "Downloading v{} — {} · {}",
                                info.version,
                                format_bytes(dl),
                                format_speed(*speed_bps),
                            ),
                        )
                    };
                    ui.label(text_regular(pct_text, 11.5, theme.text_muted));
                    draw_neutral_progress_bar(ui, theme, frac, total.is_none());
                    if ui
                        .add(
                            egui::Button::new(text_regular("Cancel", 11.5, theme.text_muted))
                                .fill(egui::Color32::TRANSPARENT)
                                .stroke(egui::Stroke::new(1.0_f32, theme.border_subtle))
                                .corner_radius(egui::CornerRadius::same(6))
                                .min_size(egui::vec2(72.0, 25.0)),
                        )
                        .clicked()
                    {
                        cancel_now = true;
                    }
                }
                UpdatePhase::Downloaded { info, path } => {
                    egui::Frame::new()
                        .fill(theme.bg_callout)
                        .stroke(egui::Stroke::new(1.0_f32, theme.dot_ready))
                        .corner_radius(egui::CornerRadius::same(6))
                        .inner_margin(egui::Margin::same(10))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.spacing_mut().item_spacing.y = 5.0;
                            ui.label(text_semibold(
                                format!("Downloaded v{}", info.version),
                                12.5,
                                theme.dot_ready,
                            ));
                            let fname = path
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("LLM-Grammarly-macOS.dmg");
                            ui.label(text_regular(
                                format!(
                                    "Saved as {fname}. Open the .dmg file and drag LLM-Grammarly.app into Applications."
                                ),
                                11.5,
                                theme.text_muted,
                            ));
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                if primary_button(
                                    ui,
                                    theme,
                                    "Open Folder",
                                    true,
                                    egui::vec2(106.0, 26.0),
                                    12.0,
                                )
                                .clicked()
                                {
                                    if let Some(parent) = path.parent() {
                                        open_folder_path = Some(parent.to_path_buf());
                                    }
                                }
                                if ui
                                    .add(
                                        egui::Button::new(text_semibold(
                                            "Release Notes",
                                            11.5,
                                            theme.text_primary,
                                        ))
                                        .fill(theme.btn_sec_bg)
                                        .stroke(egui::Stroke::new(1.0_f32, theme.border_med))
                                        .corner_radius(egui::CornerRadius::same(6))
                                        .min_size(egui::vec2(104.0, 26.0)),
                                    )
                                    .clicked()
                                {
                                    open_notes_url = Some(info.release_url.clone());
                                }
                            });
                        });
                }
                UpdatePhase::Error {
                    message,
                    retry_info,
                } => {
                    let msg = message.clone();
                    let retry = retry_info.clone();
                    self.render_error_banner(ui, theme, &msg);
                    if let Some(info) = retry {
                        if primary_button(
                            ui,
                            theme,
                            &format!("Download v{}", info.version),
                            true,
                            egui::vec2(132.0, 27.0),
                            12.0,
                        )
                        .clicked()
                        {
                            download_now = Some(info);
                        }
                    }
                }
            }

            if cancel_now {
                self.cancel_update_download();
            }
            if let Some(info) = download_now {
                self.start_update_download(info, ctx);
            }
            if let Some(url) = open_notes_url {
                ctx.open_url(egui::OpenUrl::new_tab(url));
            }
            if let Some(folder) = open_folder_path {
                if let Err(err) = open_folder_in_explorer(&folder) {
                    self.update_state.phase = UpdatePhase::Error {
                        message: err.to_string(),
                        retry_info: None,
                    };
                }
            }
        });
    }

    fn render_settings_hotkeys(
        &mut self,
        ui: &mut egui::Ui,
        theme: &ThemeColors,
        phase: &AppPhase,
        error: Option<&str>,
    ) {
        card_frame(theme).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing = egui::vec2(8.0, 10.0);
            section_overline(ui, theme, "GLOBAL HOTKEYS");

            let is_busy_hotkey = matches!(
                phase,
                AppPhase::Loading | AppPhase::Fixing { .. } | AppPhase::Unloading
            );
            let fix_desc = "Fix selection or all";
            let fix_secondary = if self.config.hotkey.is_some() {
                Some("Unbind")
            } else {
                Some("Reset")
            };
            match render_hotkey_row(
                ui,
                theme,
                self.config.hotkey.map(|b| b.display_label()),
                fix_desc,
                self.recording_hotkey == Some(HotkeyTarget::Fix),
                is_busy_hotkey,
                fix_secondary,
                "Set Hotkey",
            ) {
                HotkeyRowAction::ToggleRecord => self.toggle_recording(HotkeyTarget::Fix),
                HotkeyRowAction::Secondary => {
                    if self.config.hotkey.is_some() {
                        self.unbind_hotkey(HotkeyTarget::Fix);
                    } else {
                        let def = HotkeyBinding::default();
                        if let Some(conflict_name) =
                            self.find_hotkey_conflict(HotkeyTarget::Fix, def)
                        {
                            self.state.lock().unwrap().error = Some(format!(
                                "Cannot reset: {} is currently used by {conflict_name} hotkey",
                                def.display_label()
                            ));
                        } else {
                            self.config.hotkey = Some(def);
                            *self.shared_hotkey.lock().unwrap() = Some(def);
                            self.save_current_config();
                            let _ = self.ctrl_tx.send(CtrlCmd::UpdateHotkey(Some(def)));
                        }
                    }
                }
                HotkeyRowAction::None => {}
            }

            let is_busy_power = matches!(
                phase,
                AppPhase::Loading
                    | AppPhase::Fixing { .. }
                    | AppPhase::Unloading
                    | AppPhase::Downloading { .. }
            );
            match render_hotkey_row(
                ui,
                theme,
                self.config.toggle_power_hotkey.map(|b| b.display_label()),
                "On / Off",
                self.recording_hotkey == Some(HotkeyTarget::TogglePower),
                is_busy_power,
                self.config.toggle_power_hotkey.map(|_| "Clear"),
                "Set Hotkey",
            ) {
                HotkeyRowAction::ToggleRecord => self.toggle_recording(HotkeyTarget::TogglePower),
                HotkeyRowAction::Secondary => self.unbind_hotkey(HotkeyTarget::TogglePower),
                HotkeyRowAction::None => {}
            }

            match render_hotkey_row(
                ui,
                theme,
                self.config.rewrite_hotkey.map(|b| b.display_label()),
                "Rewrite clarity",
                self.recording_hotkey == Some(HotkeyTarget::Rewrite),
                is_busy_hotkey,
                self.config.rewrite_hotkey.map(|_| "Clear"),
                "Set Hotkey",
            ) {
                HotkeyRowAction::ToggleRecord => self.toggle_recording(HotkeyTarget::Rewrite),
                HotkeyRowAction::Secondary => self.unbind_hotkey(HotkeyTarget::Rewrite),
                HotkeyRowAction::None => {}
            }

            if let Some(hint) = &self.hotkey_hint {
                ui.label(text_semibold(hint, 11.5, theme.dot_busy));
            }

            if let Some(err_msg) = error {
                self.render_error_banner(ui, theme, err_msg);
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn render_settings_models(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        theme: &ThemeColors,
        phase: &AppPhase,
        error: Option<&str>,
        cached_size: Option<u64>,
        part_size: Option<u64>,
        normalized_preview: Option<&str>,
        is_different_from_active: bool,
        is_compute_changed: bool,
        doc_busy: bool,
    ) {
        let is_downloading = matches!(phase, AppPhase::Downloading { .. });
        let is_busy_loading = matches!(
            phase,
            AppPhase::Loading | AppPhase::Unloading | AppPhase::Fixing { .. }
        );
        let is_on = phase.is_on();
        let can_act = !is_downloading && !is_busy_loading && !doc_busy;
        let storage_dir = self.current_storage_dir();
        let active_path_opt = self.state.lock().unwrap().active_model_path.clone();
        let cached_list: Vec<CachedModelFile> = self.file_cache.models().to_vec();
        let preview_path = normalized_preview.map(|u| local_model_path(&storage_dir, u));
        let is_custom_http = normalized_preview
            .is_some_and(|u| !is_local_model_url(u) && preset_for_url(Some(u)).is_none());

        card_frame(theme).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);

            ui.horizontal(|ui| {
                ui.label(heading_with_subtitle(
                    "Curated Models",
                    "(GGUF)",
                    14.5,
                    11.5,
                    theme,
                ));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let active_or_selected = active_path_opt
                        .as_deref()
                        .and_then(|p| p.file_name().and_then(|s| s.to_str()))
                        .map(|name| {
                            preset_for_filename(name)
                                .map(|p| p.name.to_string())
                                .unwrap_or_else(|| shorten_middle(name, 22))
                        })
                        .or_else(|| {
                            normalized_preview.map(|u| {
                                preset_for_url(Some(u))
                                    .map(|p| p.name.to_string())
                                    .unwrap_or_else(|| shorten_middle(&display_model_name(u), 22))
                            })
                        });
                    if let Some(name) = active_or_selected {
                        let label = if is_on {
                            format!("Active · {name}")
                        } else {
                            format!("Selected · {name}")
                        };
                        ui.label(text_regular(label, 11.5, theme.text_muted));
                    }
                });
            });

            for tier in MODEL_TIERS {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;
                    ui.label(text_semibold(tier.label(), 12.0, theme.text_primary));
                    ui.label(text_regular(
                        format!("· {}", tier.subtitle()),
                        11.0,
                        theme.text_muted,
                    ));
                });

                for preset in MODEL_PRESETS.iter().filter(|p| p.tier == tier) {
                    let row_path = local_model_path(&storage_dir, preset.url);
                    let row_part_path = partial_download_path(&row_path);
                    let row_cached = cached_list
                        .iter()
                        .find(|m| !m.is_partial && m.path == row_path);
                    let row_partial = cached_list
                        .iter()
                        .find(|m| m.is_partial && m.path == row_part_path);
                    let row_is_active = is_on && active_path_opt.as_ref() == Some(&row_path);
                    let row_is_selected = normalized_preview == Some(preset.url);
                    let row_stroke = if row_is_active || (!is_on && row_is_selected) {
                        theme.accent_border
                    } else {
                        theme.border_subtle
                    };
                    let row_fill = if row_is_active || (!is_on && row_is_selected) {
                        theme.accent_soft
                    } else {
                        theme.bg_callout
                    };

                    let row_resp = egui::Frame::new()
                        .fill(row_fill)
                        .stroke(egui::Stroke::new(1.0_f32, row_stroke))
                        .corner_radius(egui::CornerRadius::same(7))
                        .inner_margin(egui::Margin::symmetric(10, 7))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                ui.vertical(|ui| {
                                    ui.spacing_mut().item_spacing.y = 2.0;
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 6.0;
                                        ui.label(text_bold(
                                            preset.name,
                                            12.5,
                                            theme.text_primary,
                                        ));
                                        ui.label(text_regular(
                                            preset.size_label,
                                            11.0,
                                            theme.text_muted,
                                        ));
                                        if preset.is_default {
                                            ui.label(text_semibold(
                                                "Default",
                                                10.5,
                                                theme.accent_text,
                                            ));
                                        }
                                        if preset.is_uncensored {
                                            ui.label(text_regular(
                                                "Uncensored",
                                                10.5,
                                                theme.text_muted,
                                            ));
                                        }
                                        if !preset.supports_wrong_words {
                                            ui.label(text_regular(
                                                "Grammar only",
                                                10.5,
                                                theme.dot_busy,
                                            ));
                                        }
                                        if row_cached.is_some() && !row_is_active {
                                            ui.label(text_semibold(
                                                "Cached",
                                                10.5,
                                                theme.dot_ready,
                                            ));
                                        } else if row_partial.is_some() {
                                            ui.label(text_semibold(
                                                "Partial",
                                                10.5,
                                                theme.dot_busy,
                                            ));
                                        }
                                    });
                                    ui.label(text_regular(
                                        preset.tagline,
                                        11.0,
                                        theme.text_muted,
                                    ));
                                });

                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if row_is_active {
                                            if is_compute_changed {
                                                if ui
                                                    .add_enabled(
                                                        can_act,
                                                        egui::Button::new(text_semibold(
                                                            "Reload",
                                                            11.5,
                                                            theme.text_primary,
                                                        ))
                                                        .fill(theme.btn_sec_bg)
                                                        .stroke(egui::Stroke::new(
                                                            1.0_f32,
                                                            theme.border_med,
                                                        ))
                                                        .corner_radius(egui::CornerRadius::same(6))
                                                        .min_size(egui::vec2(64.0, 25.0)),
                                                    )
                                                    .clicked()
                                                {
                                                    let _ = self.ctrl_tx.send(
                                                        CtrlCmd::DownloadModel(
                                                            preset.url.to_string(),
                                                            storage_dir.clone(),
                                                            self.config.compute_mode,
                                                        ),
                                                    );
                                                }
                                            } else {
                                                ui.label(text_semibold(
                                                    "Active",
                                                    11.5,
                                                    theme.dot_ready,
                                                ));
                                            }
                                        } else if !is_on
                                            && row_is_selected
                                            && row_cached.is_some()
                                        {
                                            ui.label(text_semibold(
                                                "Selected",
                                                11.5,
                                                theme.text_muted,
                                            ));
                                        } else if row_cached.is_some() {
                                            let lbl = if is_on { "Switch" } else { "Use" };
                                            if ui
                                                .add_enabled(
                                                    can_act,
                                                    egui::Button::new(text_semibold(
                                                        lbl,
                                                        11.5,
                                                        theme.text_primary,
                                                    ))
                                                    .fill(theme.btn_sec_bg)
                                                    .stroke(egui::Stroke::new(
                                                        1.0_f32,
                                                        theme.border_med,
                                                    ))
                                                    .corner_radius(egui::CornerRadius::same(6))
                                                    .min_size(egui::vec2(62.0, 25.0)),
                                                )
                                                .clicked()
                                            {
                                                self.apply_model_url(preset.url);
                                                if is_on {
                                                    let _ = self.ctrl_tx.send(
                                                        CtrlCmd::DownloadModel(
                                                            preset.url.to_string(),
                                                            storage_dir.clone(),
                                                            self.config.compute_mode,
                                                        ),
                                                    );
                                                } else {
                                                    let mut s = self.state.lock().unwrap();
                                                    s.notice =
                                                        format!("Selected {} · Ready", preset.name);
                                                    s.error = None;
                                                }
                                                ctx.request_repaint();
                                            }
                                        } else {
                                            let (lbl, min_w) = if row_partial.is_some() {
                                                ("Resume", 68.0)
                                            } else if is_on {
                                                ("Download & Switch", 120.0)
                                            } else {
                                                ("Download", 78.0)
                                            };
                                            if ui
                                                .add_enabled(
                                                    can_act,
                                                    egui::Button::new(text_semibold(
                                                        lbl,
                                                        11.5,
                                                        theme.text_primary,
                                                    ))
                                                    .fill(theme.btn_sec_bg)
                                                    .stroke(egui::Stroke::new(
                                                        1.0_f32,
                                                        theme.border_med,
                                                    ))
                                                    .corner_radius(egui::CornerRadius::same(6))
                                                    .min_size(egui::vec2(min_w, 25.0)),
                                                )
                                                .clicked()
                                            {
                                                self.apply_model_url(preset.url);
                                                let _ = self.ctrl_tx.send(CtrlCmd::DownloadModel(
                                                    preset.url.to_string(),
                                                    storage_dir.clone(),
                                                    self.config.compute_mode,
                                                ));
                                                ctx.request_repaint();
                                            }
                                        }
                                    },
                                );
                            });
                        })
                        .response;
                    row_resp.on_hover_text(preset.tooltip);
                }
            }

            ui.horizontal(|ui| {
                ui.label(text_semibold("Compute", 13.0, theme.text_primary));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let can_change_compute = !is_downloading && !is_busy_loading;

                    if is_compute_changed
                        && ui
                            .add_enabled(
                                can_act,
                                egui::Button::new(text_semibold(
                                    "Reload Model",
                                    11.5,
                                    theme.text_primary,
                                ))
                                .fill(theme.btn_sec_bg)
                                .stroke(egui::Stroke::new(1.0_f32, theme.border_med))
                                .corner_radius(egui::CornerRadius::same(6))
                                .min_size(egui::vec2(92.0, 26.0)),
                            )
                            .clicked()
                    {
                        let _ = self.ctrl_tx.send(CtrlCmd::DownloadModel(
                            self.url_input.clone(),
                            storage_dir.clone(),
                            self.config.compute_mode,
                        ));
                    }

                    if chip_button(
                        ui,
                        theme,
                        "CPU Only",
                        self.config.compute_mode == ComputeMode::Cpu,
                        can_change_compute,
                        egui::vec2(78.0, 26.0),
                        12.0,
                    )
                    .on_hover_text(
                        "Run inference strictly on CPU (avoids Metal GPU overhead)",
                    )
                    .clicked()
                        && self.config.compute_mode != ComputeMode::Cpu
                    {
                        self.config.compute_mode = ComputeMode::Cpu;
                        *self.shared_compute_mode.lock().unwrap() = ComputeMode::Cpu;
                        self.save_current_config();
                    }

                    if chip_button(
                        ui,
                        theme,
                        "Auto",
                        self.config.compute_mode == ComputeMode::Auto,
                        can_change_compute,
                        egui::vec2(60.0, 26.0),
                        12.0,
                    )
                    .on_hover_text(
                        "Use Apple Metal GPU if available with automatic CPU fallback",
                    )
                    .clicked()
                        && self.config.compute_mode != ComputeMode::Auto
                    {
                        self.config.compute_mode = ComputeMode::Auto;
                        *self.shared_compute_mode.lock().unwrap() = ComputeMode::Auto;
                        self.save_current_config();
                    }
                });
            });

            ui.add_space(2.0);
            hairline_divider(ui, theme);
            ui.add_space(2.0);

            let custom_summary = if is_custom_http {
                "Custom active"
            } else {
                "Optional"
            };
            if collapsible_section_header(
                ui,
                theme,
                "Custom Hugging Face URL",
                custom_summary,
                self.show_custom_model_url,
                true,
            )
            .clicked()
            {
                self.show_custom_model_url = !self.show_custom_model_url;
            }

            if self.show_custom_model_url {
                let cache_label = match cached_size {
                    Some(sz) => format!("Cached · {}", format_bytes(sz)),
                    None if part_size.is_some() => {
                        format!("Partial · {}", format_bytes(part_size.unwrap()))
                    }
                    None => "Not downloaded".to_string(),
                };

                let resp = ui.add_enabled(
                    !is_downloading,
                    egui::TextEdit::singleline(&mut self.url_input)
                        .desired_width(f32::INFINITY)
                        .hint_text("https://huggingface.co/.../model.gguf")
                        .margin(egui::Margin::symmetric(8, 6)),
                );
                if resp.changed() {
                    *self.shared_url.lock().unwrap() = self.url_input.clone();
                    if let Ok(norm) = normalize_model_url(&self.url_input) {
                        self.config.model_url = norm;
                        self.mark_config_dirty(ctx);
                    }
                }
                if resp.lost_focus() {
                    self.flush_dirty_config(true);
                }

                ui.horizontal(|ui| {
                    if let Some(norm) = normalized_preview {
                        ui.label(text_regular(
                            format!("File: {}", display_model_name(norm)),
                            11.5,
                            theme.text_muted,
                        ));
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(text_regular(cache_label, 11.5, theme.text_muted));
                    });
                });

                let dl_label = if is_different_from_active {
                    if cached_size.is_some() {
                        "Switch Model"
                    } else {
                        "Download & Switch"
                    }
                } else if is_compute_changed {
                    "Reload Model"
                } else if cached_size.is_some() {
                    "Model Ready"
                } else if part_size.is_some() {
                    "Resume Download"
                } else {
                    "Download Model"
                };

                let can_click_dl = can_act
                    && (cached_size.is_none() || is_different_from_active || is_compute_changed);

                if primary_button(
                    ui,
                    theme,
                    dl_label,
                    can_click_dl,
                    egui::vec2(140.0, 28.0),
                    12.5,
                )
                .clicked()
                {
                    let url = self.url_input.clone();
                    if let Ok(norm) = normalize_model_url(&url) {
                        self.url_input = norm.clone();
                        self.config.model_url = norm.clone();
                        *self.shared_url.lock().unwrap() = norm;
                        self.save_current_config();
                    } else {
                        self.flush_dirty_config(true);
                    }
                    let dir = self.current_storage_dir();
                    let _ = self.ctrl_tx.send(CtrlCmd::DownloadModel(
                        self.url_input.clone(),
                        dir,
                        self.config.compute_mode,
                    ));
                }
            }

            ui.add_space(2.0);
            hairline_divider(ui, theme);
            ui.add_space(2.0);

            // Model Storage Folder selector
            let is_custom_dir = self.config.model_dir.is_some();
            ui.horizontal(|ui| {
                ui.label(text_bold("Model Storage Folder", 14.5, theme.text_primary));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let tag = if is_custom_dir {
                        "Custom folder"
                    } else {
                        "App Support folder"
                    };
                    ui.label(text_regular(tag, 11.5, theme.text_muted));
                });
            });

            ui.horizontal(|ui| {
                let btn_space = if is_custom_dir { 210.0 } else { 150.0 };
                let edit_w = (ui.available_width() - btn_space).max(110.0);
                let dir_resp = ui.add_enabled(
                    !is_downloading,
                    egui::TextEdit::singleline(&mut self.dir_input)
                        .desired_width(edit_w)
                        .hint_text("Folder to save .gguf models")
                        .margin(egui::Margin::symmetric(8, 5)),
                );
                if dir_resp.changed() {
                    let dir = self.current_storage_dir();
                    self.config.model_dir = if dir == default_model_dir() {
                        None
                    } else {
                        Some(self.dir_input.trim().to_string())
                    };
                    *self.shared_dir.lock().unwrap() = dir;
                    self.mark_config_dirty(ctx);
                }
                if dir_resp.lost_focus() {
                    self.flush_dirty_config(true);
                }

                let browsing = self.browsing_folder.load(Ordering::Relaxed);
                if ui
                    .add_enabled(
                        !is_downloading && !browsing,
                        egui::Button::new(text_semibold("Browse...", 12.0, theme.text_primary))
                            .fill(theme.btn_sec_bg)
                            .stroke(egui::Stroke::new(1.0_f32, theme.border_med))
                            .corner_radius(egui::CornerRadius::same(6))
                            .min_size(egui::vec2(72.0, 27.0)),
                    )
                    .clicked()
                {
                    self.browsing_folder.store(true, Ordering::Relaxed);
                    let guard = FolderPickerGuard {
                        flag: Arc::clone(&self.browsing_folder),
                        ctx: ctx.clone(),
                    };
                    let state_c = Arc::clone(&self.state);
                    let init_dir = self.current_storage_dir();
                    let _ = thread::Builder::new()
                        .name("folder-picker".to_string())
                        .spawn(move || {
                            let _guard = guard;
                            if let Some(chosen) = pick_folder_dialog(Some(&init_dir)) {
                                state_c.lock().unwrap().picked_folder = Some(chosen);
                            }
                        });
                }

                if ui
                    .add(
                        egui::Button::new(text_semibold("Open", 11.5, theme.text_primary))
                            .fill(theme.btn_sec_bg)
                            .stroke(egui::Stroke::new(1.0_f32, theme.border_med))
                            .corner_radius(egui::CornerRadius::same(6))
                            .min_size(egui::vec2(50.0, 27.0)),
                    )
                    .on_hover_text("Open model storage folder")
                    .clicked()
                {
                    let dir = self.current_storage_dir();
                    if let Err(e) = fs::create_dir_all(&dir)
                        .map_err(anyhow::Error::from)
                        .and_then(|()| open_folder_in_explorer(&dir))
                    {
                        self.state.lock().unwrap().error = Some(e.to_string());
                    }
                }

                if is_custom_dir
                    && ui
                        .add_enabled(
                            !is_downloading,
                            egui::Button::new(text_regular("Reset", 11.5, theme.text_muted))
                                .fill(egui::Color32::TRANSPARENT)
                                .stroke(egui::Stroke::new(1.0_f32, theme.border_subtle))
                                .corner_radius(egui::CornerRadius::same(6))
                                .min_size(egui::vec2(50.0, 27.0)),
                        )
                        .clicked()
                {
                    self.apply_storage_dir(default_model_dir());
                }
            });

            // Downloaded Models disk manager
            if !cached_list.is_empty() {
                ui.add_space(2.0);
                hairline_divider(ui, theme);
                ui.add_space(2.0);

                let total_bytes: u64 = cached_list.iter().map(|m| m.size_bytes).sum();
                ui.horizontal(|ui| {
                    ui.label(text_bold("Downloaded Models", 13.5, theme.text_primary));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(text_regular(
                            format!(
                                "{} file{} · {}",
                                cached_list.len(),
                                if cached_list.len() == 1 { "" } else { "s" },
                                format_bytes(total_bytes)
                            ),
                            11.5,
                            theme.text_muted,
                        ));
                    });
                });

                let mut delete_now: Option<PathBuf> = None;
                for m in &cached_list {
                    let is_active = is_on && active_path_opt.as_ref() == Some(&m.path);
                    let is_selected = !is_on && !m.is_partial && preview_path.as_ref() == Some(&m.path);
                    let is_confirming = self.confirm_delete_model.as_ref() == Some(&m.path);
                    egui::Frame::new()
                        .fill(theme.bg_callout)
                        .stroke(egui::Stroke::new(1.0_f32, theme.border_subtle))
                        .corner_radius(egui::CornerRadius::same(6))
                        .inner_margin(egui::Margin::symmetric(8, 6))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                ui.label(text_semibold(
                                    shorten_middle(&m.file_name, 26),
                                    12.0,
                                    theme.text_primary,
                                ))
                                .on_hover_text(&m.file_name);
                                ui.label(text_regular(
                                    format_bytes(m.size_bytes),
                                    11.0,
                                    theme.text_muted,
                                ));
                                if is_active {
                                    ui.label(text_semibold("Active", 11.0, theme.dot_ready));
                                } else if is_selected {
                                    ui.label(text_semibold("Selected", 11.0, theme.text_muted));
                                } else if m.is_partial {
                                    ui.label(text_semibold("Partial", 11.0, theme.dot_busy));
                                }

                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if is_confirming {
                                            if ui
                                                .add_enabled(
                                                    !is_downloading && !is_active,
                                                    egui::Button::new(text_semibold(
                                                        "Confirm?",
                                                        11.0,
                                                        theme.error_text,
                                                    ))
                                                    .fill(theme.error_bg)
                                                    .stroke(egui::Stroke::new(
                                                        1.0_f32,
                                                        theme.error_border,
                                                    ))
                                                    .corner_radius(egui::CornerRadius::same(5))
                                                    .min_size(egui::vec2(66.0, 22.0)),
                                                )
                                                .clicked()
                                            {
                                                delete_now = Some(m.path.clone());
                                            }
                                            if ui
                                                .add(
                                                    egui::Button::new(text_regular(
                                                        "Cancel",
                                                        11.0,
                                                        theme.text_muted,
                                                    ))
                                                    .fill(egui::Color32::TRANSPARENT)
                                                    .stroke(egui::Stroke::new(
                                                        1.0_f32,
                                                        theme.border_subtle,
                                                    ))
                                                    .corner_radius(egui::CornerRadius::same(5))
                                                    .min_size(egui::vec2(50.0, 22.0)),
                                                )
                                                .clicked()
                                            {
                                                self.confirm_delete_model = None;
                                            }
                                        } else {
                                            if ui
                                                .add_enabled(
                                                    !is_downloading && !is_active,
                                                    egui::Button::new(text_regular(
                                                        "Delete",
                                                        11.0,
                                                        if is_active {
                                                            theme.text_subtle
                                                        } else {
                                                            theme.text_muted
                                                        },
                                                    ))
                                                    .fill(egui::Color32::TRANSPARENT)
                                                    .stroke(egui::Stroke::new(
                                                        1.0_f32,
                                                        theme.border_subtle,
                                                    ))
                                                    .corner_radius(egui::CornerRadius::same(5))
                                                    .min_size(egui::vec2(54.0, 22.0)),
                                                )
                                                .on_hover_text(if is_active {
                                                    "Unload the active model before deleting"
                                                } else {
                                                    "Delete cached file from disk"
                                                })
                                                .clicked()
                                            {
                                                self.confirm_delete_model = Some(m.path.clone());
                                            }

                                            if !m.is_partial && !is_active && !is_selected {
                                                let use_lbl = if is_on { "Switch" } else { "Use" };
                                                if ui
                                                    .add_enabled(
                                                        can_act,
                                                        egui::Button::new(text_semibold(
                                                            use_lbl,
                                                            11.0,
                                                            theme.text_primary,
                                                        ))
                                                        .fill(theme.btn_sec_bg)
                                                        .stroke(egui::Stroke::new(
                                                            1.0_f32,
                                                            theme.border_med,
                                                        ))
                                                        .corner_radius(egui::CornerRadius::same(5))
                                                        .min_size(egui::vec2(52.0, 22.0)),
                                                    )
                                                    .clicked()
                                                {
                                                    let target_url = preset_for_filename(&m.file_name)
                                                        .map(|p| p.url.to_string())
                                                        .or_else(|| {
                                                            normalized_preview
                                                                .filter(|u| {
                                                                    local_model_path(&storage_dir, u)
                                                                        == m.path
                                                                })
                                                                .map(str::to_string)
                                                        })
                                                        .unwrap_or_else(|| {
                                                            local_file_url(&m.file_name)
                                                        });
                                                    self.apply_model_url(&target_url);
                                                    if is_on {
                                                        let _ = self.ctrl_tx.send(
                                                            CtrlCmd::DownloadModel(
                                                                target_url,
                                                                storage_dir.clone(),
                                                                self.config.compute_mode,
                                                            ),
                                                        );
                                                    } else {
                                                        let disp = preset_for_filename(&m.file_name)
                                                            .map(|p| p.name)
                                                            .unwrap_or(m.file_name.as_str());
                                                        let mut s = self.state.lock().unwrap();
                                                        s.notice =
                                                            format!("Selected {disp} · Ready");
                                                        s.error = None;
                                                    }
                                                    ctx.request_repaint();
                                                }
                                            }
                                        }
                                    },
                                );
                            });
                        });
                }

                if let Some(path) = delete_now {
                    self.confirm_delete_model = None;
                    if let Err(err) = delete_cached_model_file(&path) {
                        self.state.lock().unwrap().error =
                            Some(format!("Failed to delete {}: {err}", path.display()));
                    } else {
                        self.file_cache.invalidate();
                    }
                }
            }

            if let Some(err_msg) = error {
                self.render_error_banner(ui, theme, err_msg);
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn render_settings_modal(
        &mut self,
        ctx: &egui::Context,
        theme: &ThemeColors,
        phase: &AppPhase,
        error: Option<&str>,
        cached_size: Option<u64>,
        part_size: Option<u64>,
        normalized_preview: Option<&str>,
        is_different_from_active: bool,
        is_compute_changed: bool,
        doc_busy: bool,
        was_recording_hotkey: bool,
    ) {
        let screen = ctx.screen_rect();
        let outer_pad: i8 = 16;
        let inner_size = settings_inner_size(screen, outer_pad);
        let mut should_close = false;

        let modal_id = egui::Id::new("settings_modal");
        let modal_area = egui::Area::new(modal_id)
            .kind(egui::UiKind::Modal)
            .sense(egui::Sense::hover())
            .fixed_pos(screen.min)
            .constrain_to(screen)
            .order(egui::Order::Middle)
            .interactable(true);
        let modal_frame = egui::Frame::new()
            .fill(theme.bg_window)
            .stroke(egui::Stroke::NONE)
            .corner_radius(egui::CornerRadius::ZERO)
            .shadow(egui::Shadow::NONE)
            .inner_margin(egui::Margin::same(outer_pad));

        let modal_resp = egui::Modal::new(modal_id)
            .area(modal_area)
            .backdrop_color(theme.bg_window)
            .frame(modal_frame)
            .show(ctx, |ui| {
                ui.set_width(inner_size.x);
                ui.set_height(inner_size.y);
                ui.spacing_mut().item_spacing = egui::vec2(8.0, 10.0);

                ui.horizontal(|ui| {
                    ui.label(text_bold("Settings", 17.0, theme.text_primary));
                    ui.label(text_regular(
                        format!("v{}", env!("CARGO_PKG_VERSION")),
                        11.5,
                        theme.text_subtle,
                    ));
                    ui.with_layout(
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| {
                            if ui
                                .add(
                                    egui::Button::new(text_bold(
                                        "×",
                                        15.0,
                                        theme.text_muted,
                                    ))
                                    .fill(theme.btn_sec_bg)
                                    .stroke(egui::Stroke::new(1.0_f32, theme.border_med))
                                    .corner_radius(egui::CornerRadius::same(6))
                                    .min_size(egui::vec2(26.0, 24.0)),
                                )
                                .on_hover_text("Close settings (Esc)")
                                .clicked()
                            {
                                should_close = true;
                            }
                        },
                    );
                });

                let sel_tab = match self.settings_tab {
                    SettingsTab::General => 0,
                    SettingsTab::Hotkeys => 1,
                    SettingsTab::Models => 2,
                    SettingsTab::IgnoreWords => 3,
                };
                if let Some(next) = segmented_tabs(
                    ui,
                    theme,
                    ui.id().with("settings_tabs"),
                    &["General", "Hotkeys", "Models", "Ignore Words"],
                    sel_tab,
                ) {
                    self.settings_tab = match next {
                        0 => SettingsTab::General,
                        1 => SettingsTab::Hotkeys,
                        2 => SettingsTab::Models,
                        _ => SettingsTab::IgnoreWords,
                    };
                    if self.settings_tab != SettingsTab::IgnoreWords {
                        self.ignore_state.confirm_clear_all = false;
                    }
                    if self.settings_tab != SettingsTab::Hotkeys
                        && self.recording_hotkey.is_some()
                    {
                        self.recording_hotkey = None;
                        self.shared_recording.store(false, Ordering::Relaxed);
                        self.hotkey_hint = None;
                    }
                }

                let body_h = ui.available_height().max(1.0);
                ui.allocate_ui(egui::vec2(ui.available_width(), body_h), |ui| {
                    match self.settings_tab {
                        SettingsTab::IgnoreWords => {
                            self.render_ignore_words_tab(ui, theme);
                        }
                        SettingsTab::General
                        | SettingsTab::Hotkeys
                        | SettingsTab::Models => {
                            egui::ScrollArea::vertical()
                                .id_salt("settings_modal_scroll")
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    ui.spacing_mut().item_spacing = egui::vec2(8.0, 10.0);
                                    match self.settings_tab {
                                        SettingsTab::General => {
                                            self.render_settings_general(
                                                ui,
                                                ctx,
                                                theme,
                                                phase,
                                                error,
                                                cached_size,
                                                part_size,
                                                doc_busy,
                                            );
                                        }
                                        SettingsTab::Hotkeys => {
                                            self.render_settings_hotkeys(
                                                ui, theme, phase, error,
                                            );
                                        }
                                        SettingsTab::Models => {
                                            self.render_settings_models(
                                                ui,
                                                ctx,
                                                theme,
                                                phase,
                                                error,
                                                cached_size,
                                                part_size,
                                                normalized_preview,
                                                is_different_from_active,
                                                is_compute_changed,
                                                doc_busy,
                                            );
                                        }
                                        SettingsTab::IgnoreWords => {}
                                    }
                                });
                        }
                    }
                });
            });

        let esc_close = !was_recording_hotkey
            && modal_resp.is_top_modal
            && !modal_resp.any_popup_open
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));

        if should_close || esc_close {
            self.close_settings();
        }
    }

    fn render_unsaved_doc_modal(&mut self, ctx: &egui::Context, theme: &ThemeColors) {
        let Some(action) = self.doc_state.pending_discard_action.clone() else {
            return;
        };
        let is_quit = matches!(action, PendingDocAction::QuitApp);
        let backdrop_alpha = if self.config.dark_mode { 145 } else { 90 };
        let modal_id = egui::Id::new("unsaved_doc_modal");
        let modal_frame = egui::Frame::new()
            .fill(theme.bg_window)
            .stroke(egui::Stroke::new(1.0_f32, theme.border_med))
            .corner_radius(egui::CornerRadius::same(12))
            .inner_margin(egui::Margin::same(16));

        let mut choice: Option<u8> = None;
        let modal_resp = egui::Modal::new(modal_id)
            .area(egui::Modal::default_area(modal_id).order(egui::Order::Foreground))
            .backdrop_color(egui::Color32::from_black_alpha(backdrop_alpha))
            .frame(modal_frame)
            .show(ctx, |ui| {
                ui.set_width(360.0);
                ui.spacing_mut().item_spacing = egui::vec2(8.0, 10.0);

                ui.label(text_bold(
                    "Unsaved Accepted Changes",
                    15.5,
                    theme.text_primary,
                ));
                ui.label(text_regular(
                    "You have accepted edits in Review Docs that haven't been saved to disk yet.",
                    12.5,
                    theme.text_muted,
                ));

                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let save_lbl = if is_quit {
                        "Save & Quit"
                    } else {
                        "Save & Continue"
                    };
                    if primary_button(
                        ui,
                        theme,
                        save_lbl,
                        true,
                        egui::vec2(126.0, 28.0),
                        12.0,
                    )
                    .clicked()
                    {
                        choice = Some(1);
                    }
                    if ui
                        .add(
                            egui::Button::new(text_semibold("Discard", 12.0, theme.error_text))
                                .fill(theme.error_bg)
                                .stroke(egui::Stroke::new(1.0_f32, theme.error_border))
                                .corner_radius(egui::CornerRadius::same(6))
                                .min_size(egui::vec2(82.0, 28.0)),
                        )
                        .clicked()
                    {
                        choice = Some(2);
                    }
                    if ui
                        .add(
                            egui::Button::new(text_regular("Cancel", 12.0, theme.text_muted))
                                .fill(egui::Color32::TRANSPARENT)
                                .stroke(egui::Stroke::new(1.0_f32, theme.border_subtle))
                                .corner_radius(egui::CornerRadius::same(6))
                                .min_size(egui::vec2(68.0, 28.0)),
                        )
                        .clicked()
                    {
                        choice = Some(3);
                    }
                });
            });

        let esc = modal_resp.is_top_modal
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        if esc || modal_resp.backdrop_response.clicked() || choice == Some(3) {
            self.doc_state.pending_discard_action = None;
        } else if choice == Some(1) {
            if self.perform_save() {
                self.doc_state.pending_discard_action = None;
                self.execute_pending_doc_action(action, ctx);
            } else {
                self.doc_state.pending_discard_action = None;
                self.active_tab = ActiveTab::ReviewDocs;
            }
        } else if choice == Some(2) {
            self.doc_state.pending_discard_action = None;
            self.execute_pending_doc_action(action, ctx);
        }
    }
}

/// Computes the inner Settings content size so the panel fills the full window.
fn settings_inner_size(screen: egui::Rect, outer_pad: i8) -> egui::Vec2 {
    let pad = f32::from(outer_pad) * 2.0;
    egui::vec2(
        (screen.width() - pad).max(1.0),
        (screen.height() - pad).max(1.0),
    )
}

pub fn parse_ignore_words_input(raw: &str) -> Vec<String> {
    raw.split([',', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn render_ignore_chips_row(
    ui: &mut egui::Ui,
    theme: &ThemeColors,
    existing: &[IgnoreWordEntry],
    candidates: &[String],
) -> Option<String> {
    let available: Vec<&String> = candidates
        .iter()
        .filter(|w| {
            let probe = IgnoreWordEntry {
                word: (*w).clone(),
                match_case: false,
                ignore_word_boundary: false,
            };
            !existing.iter().any(|e| ignore_word_collides(e, &probe))
        })
        .collect();
    if available.is_empty() {
        return None;
    }

    let mut clicked = None;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(5.0, 4.0);
        ui.label(text_regular("Ignore:", 11.0, theme.text_subtle));
        for word in available {
            if ui
                .add(
                    egui::Button::new(text_regular(
                        format!("+ {word}"),
                        11.0,
                        theme.text_muted,
                    ))
                    .fill(theme.bg_card)
                    .stroke(egui::Stroke::new(1.0_f32, theme.border_subtle))
                    .corner_radius(egui::CornerRadius::same(10))
                    .min_size(egui::vec2(28.0, 20.0)),
                )
                .on_hover_text(format!("Add \"{word}\" to Ignore Words"))
                .clicked()
            {
                clicked = Some(word.clone());
            }
        }
    });
    clicked
}

fn build_inline_diff_job(ops: &[DiffOp], theme: &ThemeColors) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let font_reg = font_regular(13.0);
    let font_ins = font_semibold(13.0);
    let font_arrow = font_regular(11.5);
    for (idx, op) in ops.iter().enumerate() {
        match op {
            DiffOp::Equal(s) => {
                job.append(
                    s,
                    0.0,
                    egui::TextFormat {
                        font_id: font_reg.clone(),
                        color: theme.text_primary,
                        ..Default::default()
                    },
                );
            }
            DiffOp::Delete(s) => {
                job.append(
                    s,
                    0.0,
                    egui::TextFormat {
                        font_id: font_reg.clone(),
                        color: theme.error_text,
                        background: theme.error_bg,
                        strikethrough: egui::Stroke::new(1.0_f32, theme.error_text),
                        ..Default::default()
                    },
                );
                if !s.trim().is_empty()
                    && matches!(ops.get(idx + 1), Some(DiffOp::Insert(ins)) if !ins.trim().is_empty())
                {
                    job.append(
                        " → ",
                        0.0,
                        egui::TextFormat {
                            font_id: font_arrow.clone(),
                            color: theme.text_subtle,
                            ..Default::default()
                        },
                    );
                }
            }
            DiffOp::Insert(s) => {
                job.append(
                    s,
                    0.0,
                    egui::TextFormat {
                        font_id: font_ins.clone(),
                        color: theme.dot_ready,
                        background: theme.diff_ins_bg,
                        ..Default::default()
                    },
                );
            }
        }
    }
    job
}

fn build_side_diff_jobs(
    ops: &[DiffOp],
    theme: &ThemeColors,
) -> (egui::text::LayoutJob, egui::text::LayoutJob) {
    let mut orig = egui::text::LayoutJob::default();
    let mut sug = egui::text::LayoutJob::default();
    let font_reg = font_regular(13.0);
    let font_ins = font_semibold(13.0);
    for op in ops {
        match op {
            DiffOp::Equal(s) => {
                let fmt = egui::TextFormat {
                    font_id: font_reg.clone(),
                    color: theme.text_primary,
                    ..Default::default()
                };
                orig.append(s, 0.0, fmt.clone());
                sug.append(s, 0.0, fmt);
            }
            DiffOp::Delete(s) => {
                orig.append(
                    s,
                    0.0,
                    egui::TextFormat {
                        font_id: font_reg.clone(),
                        color: theme.error_text,
                        background: theme.error_bg,
                        strikethrough: egui::Stroke::new(1.0_f32, theme.error_text),
                        ..Default::default()
                    },
                );
            }
            DiffOp::Insert(s) => {
                sug.append(
                    s,
                    0.0,
                    egui::TextFormat {
                        font_id: font_ins.clone(),
                        color: theme.dot_ready,
                        background: theme.diff_ins_bg,
                        ..Default::default()
                    },
                );
            }
        }
    }
    (orig, sug)
}

impl Drop for KeyboardLlmApp {
    fn drop(&mut self) {
        self.cancel_update_download();
        crate::taskbar::begin_shutdown();
        if let Some(cancel) = self.doc_state.cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        if let Some(join) = self.doc_state.worker_join.take() {
            let _ = join.join();
        }
        self.persist_pending_on_exit();
        let _ = self.ctrl_tx.send(CtrlCmd::ShutdownController);
        if let Some(join) = self.ctrl_join.take() {
            let _ = join.join();
        }
        if let Some(shell) = self.shell.as_ref() {
            shell.shutdown();
        }
    }
}

impl eframe::App for KeyboardLlmApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.pending_start_minimized {
            self.pending_start_minimized = false;
            if let Some(shell) = self.shell.as_ref() {
                shell.hide_window();
            }
        }

        self.track_window_geometry(ctx);
        self.flush_dirty_config(false);
        if self
            .accessibility_checked_at
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
        {
            self.accessibility_trusted = crate::hotkey::is_accessibility_trusted();
            self.accessibility_checked_at = Some(Instant::now());
        }
        if !self.accessibility_trusted {
            ctx.request_repaint_after(Duration::from_secs(1));
        }

        if ctx.input(|i| i.viewport().close_requested()) {
            let force_quit = self.state.lock().unwrap().force_quit;
            if !force_quit && self.config.minimize_to_tray_on_close && self.shell.is_some() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                if let Some(shell) = self.shell.as_ref() {
                    shell.hide_window();
                }
            } else if !force_quit
                && !self.doc_state.confirmed_quit
                && self.has_unsaved_doc_changes()
            {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.doc_state.pending_discard_action = Some(PendingDocAction::QuitApp);
            } else {
                self.cancel_update_download();
                crate::taskbar::begin_shutdown();
                if let Some(cancel) = self.doc_state.cancel.as_ref() {
                    cancel.store(true, Ordering::Relaxed);
                }
                self.persist_pending_on_exit();
                let _ = self.ctrl_tx.send(CtrlCmd::ShutdownController);
            }
        }

        self.poll_update_events(ctx);

        let was_recording_hotkey = self.recording_hotkey.is_some();
        self.handle_hotkey_recording(ctx);

        let (
            phase,
            error,
            notice,
            active_model_path,
            active_compute_mode,
            picked_folder,
            hotkey_revert,
            toggle_power_hotkey_revert,
            rewrite_hotkey_revert,
            wrong_words_sync,
            fix_history_update,
            fix_history_version,
            open_last_fix_panel,
            open_settings_panel,
        ) = {
            let mut s = self.state.lock().unwrap();
            let history_update = if s.fix_history_version != self.seen_history_version {
                Some(s.fix_history.clone())
            } else {
                None
            };
            (
                s.phase.clone(),
                s.error.clone(),
                s.notice.clone(),
                s.active_model_path.clone(),
                s.active_compute_mode,
                s.picked_folder.take(),
                s.hotkey_revert.take(),
                s.toggle_power_hotkey_revert.take(),
                s.rewrite_hotkey_revert.take(),
                s.wrong_words_sync.take(),
                history_update,
                s.fix_history_version,
                std::mem::take(&mut s.open_last_fix_panel),
                std::mem::take(&mut s.open_settings_panel),
            )
        };
        if let Some(updated_history) = fix_history_update {
            self.cached_fix_history = updated_history;
            self.seen_history_version = fix_history_version;
            self.history_index = 0;
        }
        if open_last_fix_panel {
            self.active_tab = ActiveTab::LiveFix;
            self.close_settings();
        }
        if open_settings_panel {
            self.open_settings(SettingsTab::General);
        }

        if let Some(folder) = picked_folder {
            self.apply_storage_dir(folder);
        }
        let mut config_dirty = false;
        if let Some(prev_hk) = hotkey_revert {
            self.config.hotkey = prev_hk;
            *self.shared_hotkey.lock().unwrap() = prev_hk;
            config_dirty = true;
        }
        if let Some(prev_power_hk) = toggle_power_hotkey_revert {
            self.config.toggle_power_hotkey = prev_power_hk;
            config_dirty = true;
        }
        if let Some(prev_rw_hk) = rewrite_hotkey_revert {
            self.config.rewrite_hotkey = prev_rw_hk;
            config_dirty = true;
        }
        if let Some(ww) = wrong_words_sync {
            if self.config.fix_wrong_words != ww {
                self.config.fix_wrong_words = ww;
                config_dirty = true;
            }
        }
        if config_dirty {
            self.save_current_config();
        }

        self.poll_doc_review_events(ctx, &phase, error.as_ref());
        let doc_busy = self.doc_review_busy.load(Ordering::Relaxed);

        let is_on = phase.is_on();
        let is_standby = matches!(phase, AppPhase::Standby);
        if is_on != self.last_viewport_active {
            self.last_viewport_active = is_on;
            ctx.send_viewport_cmd(egui::ViewportCommand::Icon(Some(Arc::new(
                icon::app_viewport_icon(is_on),
            ))));
        }

        let storage_dir = self.current_storage_dir();
        let normalized_preview = normalize_model_url(&self.url_input).ok();
        let preview_path = normalized_preview
            .as_deref()
            .map(|u| local_model_path(&storage_dir, u));
        let (cached_size, part_size) =
            self.file_cache
                .get(&storage_dir, preview_path.as_ref(), &phase);
        let part_path = preview_path.as_ref().map(|p| partial_download_path(p));
        let is_different_from_active =
            is_on && preview_path.is_some() && preview_path != active_model_path;
        let is_compute_changed = is_on
            && !is_different_from_active
            && Some(self.config.compute_mode) != active_compute_mode;
        let model_supports_wrong_words = if is_on {
            active_model_path
                .as_deref()
                .is_none_or(model_path_supports_wrong_word_fix)
        } else {
            supports_wrong_word_fix(normalized_preview.as_deref())
        };
        let model_supports_rewrite_clarity = if is_on {
            active_model_path
                .as_deref()
                .is_none_or(model_path_supports_rewrite_clarity)
        } else {
            supports_rewrite_clarity(normalized_preview.as_deref())
        };
        self.shared_model_supports_wrong_words
            .store(model_supports_wrong_words, Ordering::Relaxed);
        self.shared_model_supports_rewrite_clarity
            .store(model_supports_rewrite_clarity, Ordering::Relaxed);
        if let Some(sh) = self.shell.as_ref() {
            sh.sync_toggles(self.config.fix_wrong_words, model_supports_wrong_words);
        }

        if self.config.dark_mode != self.applied_dark_mode {
            apply_theme_visuals(ctx, self.config.dark_mode);
            set_window_dark_titlebar(self.hwnd_raw, self.config.dark_mode);
            self.shared_dark_mode
                .store(self.config.dark_mode, Ordering::Relaxed);
            self.applied_dark_mode = self.config.dark_mode;
        }
        let theme = ThemeColors::for_mode(self.config.dark_mode);

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(theme.bg_window)
                    .inner_margin(egui::Margin::same(16)),
            )
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing = egui::vec2(8.0, 10.0);

                // 1. Header bar
                ui.horizontal(|ui| {
                    let tex = if is_on {
                        &self.icon_tex_on
                    } else {
                        &self.icon_tex_off
                    };
                    ui.image((tex.id(), egui::vec2(26.0, 26.0)));
                    ui.add_space(5.0);
                    ui.label(text_bold("LLM Grammarly", 20.0, theme.text_primary));

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let (dot_color, status_text, status_clickable, status_tooltip): (
                            egui::Color32,
                            String,
                            bool,
                            String,
                        ) = match &phase {
                            AppPhase::Off if cached_size.is_none() => (
                                theme.dot_busy,
                                "Setup".to_string(),
                                true,
                                "No model downloaded yet — click to download and load the model"
                                    .to_string(),
                            ),
                            AppPhase::Off => (
                                theme.dot_off,
                                "Off".to_string(),
                                true,
                                "Model unloaded (RAM/VRAM free) — click to load model and turn on Live Fix"
                                    .to_string(),
                            ),
                            AppPhase::Standby => (
                                theme.dot_busy,
                                "Standby".to_string(),
                                true,
                                "Standby (RAM/VRAM free, hotkeys active) — click to load model into memory"
                                    .to_string(),
                            ),
                            AppPhase::Downloading {
                                downloaded, total, ..
                            } => {
                                let lbl = if let Some(tot) = total.filter(|&t| t > 0) {
                                    let pct = ((*downloaded as f64 / tot as f64) * 100.0)
                                        .clamp(0.0, 100.0);
                                    format!("Downloading {pct:.0}%")
                                } else {
                                    "Downloading...".to_string()
                                };
                                (
                                    theme.dot_busy,
                                    lbl,
                                    false,
                                    "Downloading model from Hugging Face...".to_string(),
                                )
                            }
                            AppPhase::Loading => (
                                theme.dot_busy,
                                "Loading...".to_string(),
                                false,
                                "Loading model into memory...".to_string(),
                            ),
                            AppPhase::On { backend_desc } => (
                                theme.dot_ready,
                                "Ready".to_string(),
                                !doc_busy,
                                if doc_busy {
                                    format!(
                                        "Loaded on {backend_desc} — finish or cancel Review Docs before unloading"
                                    )
                                } else {
                                    format!(
                                        "Model loaded on {backend_desc} — click to unload and free RAM/VRAM"
                                    )
                                },
                            ),
                            AppPhase::Fixing { .. } => (
                                theme.dot_busy,
                                "Fixing...".to_string(),
                                false,
                                "Running Live Fix inference...".to_string(),
                            ),
                            AppPhase::Unloading => (
                                theme.dot_busy,
                                "Unloading...".to_string(),
                                false,
                                "Unloading model and freeing RAM/VRAM...".to_string(),
                            ),
                        };
                        let is_ready_status = matches!(phase, AppPhase::On { .. });
                        let is_busy_status = phase.is_busy();
                        if status_pill(
                            ui,
                            &theme,
                            dot_color,
                            &status_text,
                            is_busy_status,
                            is_ready_status,
                            status_clickable,
                            &status_tooltip,
                        )
                        .clicked()
                            && status_clickable
                        {
                            if is_on {
                                let _ = self.ctrl_tx.send(CtrlCmd::TurnOff);
                            } else {
                                self.trigger_turn_on();
                            }
                        }

                        ui.add_space(6.0);
                        if settings_gear_button(ui, self.settings_open, &theme).clicked() {
                            if self.settings_open {
                                self.close_settings();
                            } else {
                                self.settings_open = true;
                            }
                        }

                        ui.add_space(6.0);
                        if theme_switch(ui, self.config.dark_mode, &theme).clicked() {
                            self.config.dark_mode = !self.config.dark_mode;
                            apply_theme_visuals(ctx, self.config.dark_mode);
                            set_window_dark_titlebar(self.hwnd_raw, self.config.dark_mode);
                            self.shared_dark_mode
                                .store(self.config.dark_mode, Ordering::Relaxed);
                            self.applied_dark_mode = self.config.dark_mode;
                            self.save_current_config();
                        }
                    });
                });

                // 1b. Tab switcher
                let selected_tab = match self.active_tab {
                    ActiveTab::LiveFix => 0,
                    ActiveTab::ReviewDocs => 1,
                };
                if let Some(next_tab) = segmented_tabs(
                    ui,
                    &theme,
                    ui.id().with("main_tabs"),
                    &["Live Fix", "Review Docs"],
                    selected_tab,
                ) {
                    self.active_tab = if next_tab == 0 {
                        ActiveTab::LiveFix
                    } else {
                        ActiveTab::ReviewDocs
                    };
                }

                match self.active_tab {
                    ActiveTab::LiveFix => {
                        let is_downloading = matches!(phase, AppPhase::Downloading { .. });
                        let show_setup_card =
                            is_downloading || (matches!(phase, AppPhase::Off) && cached_size.is_none());

                        // 2a. First-launch setup or active download card
                        if show_setup_card {
                            card_frame(&theme).show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.spacing_mut().item_spacing = egui::vec2(8.0, 9.0);

                                match &phase {
                                    AppPhase::Off => {
                                        egui::Frame::new()
                                            .fill(theme.bg_callout)
                                            .stroke(egui::Stroke::new(1.0_f32, theme.border_subtle))
                                            .corner_radius(egui::CornerRadius::same(8))
                                            .inner_margin(egui::Margin::same(10))
                                            .show(ui, |ui| {
                                                ui.set_width(ui.available_width());
                                                ui.spacing_mut().item_spacing.y = 4.0;
                                                let title = if let Some(ps) = part_size {
                                                    format!(
                                                        "Download paused — {} saved",
                                                        format_bytes(ps)
                                                    )
                                                } else {
                                                    "No model downloaded yet".to_string()
                                                };
                                                ui.label(text_bold(title, 14.5, theme.text_primary));
                                                let desc = if let Some(preset) =
                                                    preset_for_url(normalized_preview.as_deref())
                                                {
                                                    format!(
                                                        "Download {} ({}) from Hugging Face to load into memory and start fixing text.",
                                                        preset.name, preset.summary
                                                    )
                                                } else {
                                                    "Download the selected GGUF model from Hugging Face to load into memory and start fixing text."
                                                        .to_string()
                                                };
                                                ui.label(text_regular(desc, 12.0, theme.text_muted));
                                            });

                                        let btn_lbl = if part_size.is_some() {
                                            "Resume Download & Turn On"
                                        } else {
                                            "Download & Turn On"
                                        };
                                        if primary_button(
                                            ui,
                                            &theme,
                                            btn_lbl,
                                            true,
                                            egui::vec2(ui.available_width(), 36.0),
                                            13.5,
                                        )
                                        .clicked()
                                        {
                                            self.trigger_turn_on();
                                        }

                                        ui.horizontal(|ui| {
                                            if ui
                                                .add(
                                                    egui::Button::new(text_regular(
                                                        "Choose preset / folder in Settings...",
                                                        11.5,
                                                        theme.text_muted,
                                                    ))
                                                    .frame(false),
                                                )
                                                .clicked()
                                            {
                                                self.open_settings(SettingsTab::Models);
                                            }
                                            if let Some(part) =
                                                part_path.as_ref().filter(|_| part_size.is_some())
                                            {
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(egui::Align::Center),
                                                    |ui| {
                                                        if ui
                                                            .add(
                                                                egui::Button::new(text_regular(
                                                                    "Discard partial file",
                                                                    11.5,
                                                                    theme.text_muted,
                                                                ))
                                                                .frame(false),
                                                            )
                                                            .clicked()
                                                        {
                                                            crate::downloader::discard_partial_download(part);
                                                            self.file_cache.invalidate();
                                                        }
                                                    },
                                                );
                                            }
                                        });
                                    }
                                    AppPhase::Downloading {
                                        downloaded,
                                        total,
                                        speed_bps,
                                        dest_display,
                                    } => {
                                        egui::Frame::new()
                                            .fill(theme.bg_callout)
                                            .stroke(egui::Stroke::new(1.0_f32, theme.border_subtle))
                                            .corner_radius(egui::CornerRadius::same(8))
                                            .inner_margin(egui::Margin::same(10))
                                            .show(ui, |ui| {
                                                ui.set_width(ui.available_width());
                                                ui.spacing_mut().item_spacing.y = 7.0;

                                                ui.horizontal(|ui| {
                                                    ui.spinner();
                                                    let heading = if *downloaded == 0 {
                                                        "Connecting to Hugging Face..."
                                                    } else {
                                                        "Downloading model from Hugging Face..."
                                                    };
                                                    ui.label(text_bold(
                                                        heading,
                                                        14.0,
                                                        theme.text_primary,
                                                    ));
                                                    if let Some(tot) = total.filter(|&t| t > 0) {
                                                        let pct = ((*downloaded as f64 / tot as f64)
                                                            * 100.0)
                                                            .clamp(0.0, 100.0);
                                                        ui.with_layout(
                                                            egui::Layout::right_to_left(
                                                                egui::Align::Center,
                                                            ),
                                                            |ui| {
                                                                ui.label(text_bold(
                                                                    format!("{pct:.0}%"),
                                                                    14.0,
                                                                    theme.text_primary,
                                                                ));
                                                            },
                                                        );
                                                    }
                                                });

                                                let frac = total
                                                    .filter(|&t| t > 0)
                                                    .map(|t| {
                                                        (*downloaded as f32 / t as f32)
                                                            .clamp(0.0, 1.0)
                                                    })
                                                    .unwrap_or(0.0);
                                                draw_neutral_progress_bar(
                                                    ui,
                                                    &theme,
                                                    frac,
                                                    total.is_none(),
                                                );

                                                let mut stats = if let Some(tot) = total {
                                                    format!(
                                                        "{} / {}  ·  {}",
                                                        format_bytes(*downloaded),
                                                        format_bytes(*tot),
                                                        format_speed(*speed_bps)
                                                    )
                                                } else {
                                                    format!(
                                                        "{}  ·  {}",
                                                        format_bytes(*downloaded),
                                                        format_speed(*speed_bps)
                                                    )
                                                };
                                                if let Some(eta) =
                                                    format_eta(*downloaded, *total, *speed_bps)
                                                {
                                                    stats.push_str(&format!("  ·  {eta}"));
                                                }
                                                ui.label(text_semibold(
                                                    stats,
                                                    12.0,
                                                    theme.text_primary,
                                                ));

                                                let dest_short = shorten_middle(dest_display, 58);
                                                ui.label(text_regular(
                                                    format!("Saving to: {dest_short}"),
                                                    11.5,
                                                    theme.text_muted,
                                                ))
                                                .on_hover_text(dest_display);
                                            });

                                        if secondary_button(
                                            ui,
                                            &theme,
                                            "Pause / Cancel Download",
                                            36.0,
                                        )
                                        .clicked()
                                        {
                                            let _ = self.ctrl_tx.send(CtrlCmd::CancelDownload);
                                        }
                                    }
                                    _ => {}
                                }
                            });
                        }

                        if !self.accessibility_trusted {
                            egui::Frame::new()
                                .fill(theme.bg_callout)
                                .stroke(egui::Stroke::new(1.0_f32, theme.dot_busy))
                                .corner_radius(egui::CornerRadius::same(6))
                                .inner_margin(egui::Margin::symmetric(8, 6))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        ui.label(text_semibold(
                                            "Accessibility permission needed for Live Fix (Cmd+C / Cmd+V)",
                                            12.0,
                                            theme.text_primary,
                                        ));
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                if ui
                                                    .add(
                                                        egui::Button::new(text_semibold(
                                                            "Open Settings...",
                                                            11.5,
                                                            theme.text_primary,
                                                        ))
                                                        .fill(theme.btn_sec_bg)
                                                        .stroke(egui::Stroke::new(
                                                            1.0_f32,
                                                            theme.border_med,
                                                        ))
                                                        .corner_radius(egui::CornerRadius::same(5))
                                                        .min_size(egui::vec2(108.0, 24.0)),
                                                    )
                                                    .clicked()
                                                {
                                                    crate::hotkey::request_accessibility_permission();
                                                }
                                            },
                                        );
                                    });
                                });
                        }

                        // 2b. Compact Quick Toggles & Status Card
                        card_frame(&theme).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.spacing_mut().item_spacing = egui::vec2(8.0, 7.0);

                            if matches!(phase, AppPhase::Off) && cached_size.is_some() {
                                ui.horizontal(|ui| {
                                    ui.label(text_regular(
                                        "Model unloaded (RAM/VRAM free)",
                                        12.0,
                                        theme.text_muted,
                                    ));
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if primary_button(
                                                ui,
                                                &theme,
                                                "Turn On",
                                                true,
                                                egui::vec2(82.0, 26.0),
                                                12.0,
                                            )
                                            .clicked()
                                            {
                                                self.trigger_turn_on();
                                            }
                                        },
                                    );
                                });
                                hairline_divider(ui, &theme);
                            } else if is_standby {
                                ui.horizontal(|ui| {
                                    ui.label(text_semibold(
                                        "Standby · RAM/VRAM free",
                                        12.0,
                                        theme.dot_busy,
                                    ));
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.spacing_mut().item_spacing.x = 6.0;
                                            if ui
                                                .add(
                                                    egui::Button::new(text_regular(
                                                        "Turn Off",
                                                        11.5,
                                                        theme.text_muted,
                                                    ))
                                                    .fill(egui::Color32::TRANSPARENT)
                                                    .stroke(egui::Stroke::new(
                                                        1.0_f32,
                                                        theme.border_subtle,
                                                    ))
                                                    .corner_radius(egui::CornerRadius::same(5))
                                                    .min_size(egui::vec2(60.0, 24.0)),
                                                )
                                                .on_hover_text("Turn off completely and disable hotkeys")
                                                .clicked()
                                            {
                                                let _ = self.ctrl_tx.send(CtrlCmd::TurnOff);
                                            }
                                            if ui
                                                .add(
                                                    egui::Button::new(text_semibold(
                                                        "Load Now",
                                                        11.5,
                                                        theme.text_primary,
                                                    ))
                                                    .fill(theme.btn_sec_bg)
                                                    .stroke(egui::Stroke::new(
                                                        1.0_f32,
                                                        theme.border_med,
                                                    ))
                                                    .corner_radius(egui::CornerRadius::same(5))
                                                    .min_size(egui::vec2(76.0, 24.0)),
                                                )
                                                .on_hover_text("Load model into memory now")
                                                .clicked()
                                            {
                                                self.trigger_turn_on();
                                            }
                                        },
                                    );
                                });
                                hairline_divider(ui, &theme);
                            }

                            let is_fixing = matches!(phase, AppPhase::Fixing { .. });

                            let wrong_word_hover = if model_supports_wrong_words {
                                "Uses sentence context to fix muscle-memory wrong words, homophones, and accidentally skipped missing words without rephrasing"
                            } else {
                                "Disabled on Qwen3.5-0.8B — switch to Qwen3.5-4B, Gemma 4 E2B, Qwen3.5-2B, or a custom model in Settings to enable"
                            };
                            let wrong_word_resp = inline_switch_row(
                                ui,
                                &theme,
                                egui::Id::new("fix_wrong_words_switch"),
                                "Fix wrong words (context)",
                                self.config.fix_wrong_words && model_supports_wrong_words,
                                !is_fixing && model_supports_wrong_words,
                            )
                            .on_hover_text(wrong_word_hover);
                            if wrong_word_resp.clicked() {
                                self.config.fix_wrong_words = !self.config.fix_wrong_words;
                                self.shared_fix_wrong_words
                                    .store(self.config.fix_wrong_words, Ordering::Relaxed);
                                self.save_current_config();
                                if let Some(sh) = self.shell.as_ref() {
                                    sh.sync_toggles(
                                        self.config.fix_wrong_words,
                                        model_supports_wrong_words,
                                    );
                                }
                            }

                            if matches!(phase, AppPhase::Fixing { .. }) {
                                ui.horizontal(|ui| {
                                    ui.spinner();
                                    ui.label(text_regular(&notice, 11.5, theme.text_muted));
                                });
                            } else if !is_downloading {
                                ui.label(text_regular(&notice, 11.5, theme.text_muted));
                            }

                            if let Some(err_msg) = error.as_deref() {
                                self.render_error_banner(ui, &theme, err_msg);
                            }
                        });

                        // 2c. Auto-Scaling Last Fix Diff Card
                        let cached_history = std::mem::take(&mut self.cached_fix_history);
                        let cleared_history = self.render_last_fix_diff_card(
                            ui,
                            ctx,
                            &theme,
                            &cached_history,
                            is_on,
                            is_standby,
                            cached_size.is_some(),
                        );
                        if cleared_history {
                            ctx.request_repaint();
                        } else {
                            self.cached_fix_history = cached_history;
                        }

                        // 2d. Minimal Bottom Footer
                        ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                            ui.horizontal(|ui| {
                                let fix_shortcut = match self.config.hotkey {
                                    Some(hk) => format!("Fix: {}", hk.display_label()),
                                    None => "Fix: Unbound".to_string(),
                                };
                                if ui
                                    .add(
                                        egui::Button::new(text_regular(
                                            fix_shortcut,
                                            11.5,
                                            theme.text_muted,
                                        ))
                                        .frame(false),
                                    )
                                    .on_hover_text("Open Hotkeys in Settings")
                                    .clicked()
                                {
                                    self.open_settings(SettingsTab::Hotkeys);
                                }

                                ui.label(text_regular("·", 11.5, theme.text_subtle));

                                let model_short = if let Some(preset) =
                                    preset_for_url(normalized_preview.as_deref())
                                {
                                    preset.name.to_string()
                                } else if let Some(norm) = normalized_preview.as_deref() {
                                    let fname = display_model_name(norm);
                                    if let Some(preset) = preset_for_filename(&fname) {
                                        preset.name.to_string()
                                    } else {
                                        shorten_middle(&fname, 22)
                                    }
                                } else {
                                    "Custom model".to_string()
                                };
                                if ui
                                    .add(
                                        egui::Button::new(text_regular(
                                            model_short,
                                            11.5,
                                            theme.text_muted,
                                        ))
                                        .frame(false),
                                    )
                                    .on_hover_text("Open Models & Storage in Settings")
                                    .clicked()
                                {
                                    self.open_settings(SettingsTab::Models);
                                }

                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if self.shell.is_some()
                                            && ui
                                                .add(
                                                    egui::Button::new(text_semibold(
                                                        "Hide to Menu Bar",
                                                        12.0,
                                                        theme.text_muted,
                                                    ))
                                                    .frame(false),
                                                )
                                                .clicked()
                                        {
                                            if let Some(shell) = self.shell.as_ref() {
                                                shell.hide_window();
                                            }
                                        }
                                    },
                                );
                            });
                        });
                    }
                    ActiveTab::ReviewDocs => {
                        self.render_review_docs_tab(
                            ui,
                            ctx,
                            &theme,
                            &phase,
                            cached_size.is_some(),
                            model_supports_wrong_words,
                            model_supports_rewrite_clarity,
                        );
                    }
                }
            });

        if self.settings_open {
            self.render_settings_modal(
                ctx,
                &theme,
                &phase,
                error.as_deref(),
                cached_size,
                part_size,
                normalized_preview.as_deref(),
                is_different_from_active,
                is_compute_changed,
                doc_busy,
                was_recording_hotkey,
            );
        }

        if self.doc_state.pending_discard_action.is_some() {
            self.render_unsaved_doc_modal(ctx, &theme);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_diff_inserts_arrow_between_word_replacement_but_not_whitespace() {
        let theme = ThemeColors::dark();
        let word_ops = vec![
            DiffOp::Equal("Set ".to_string()),
            DiffOp::Delete("teh".to_string()),
            DiffOp::Insert("the".to_string()),
            DiffOp::Equal(" printer".to_string()),
        ];
        let job = build_inline_diff_job(&word_ops, &theme);
        assert!(job.text.contains("teh → the"));

        let ws_ops = vec![
            DiffOp::Equal("hello".to_string()),
            DiffOp::Delete("  ".to_string()),
            DiffOp::Insert(" ".to_string()),
            DiffOp::Equal("world".to_string()),
        ];
        let ws_job = build_inline_diff_job(&ws_ops, &theme);
        assert!(!ws_job.text.contains("→"));
    }

    #[test]
    fn parse_ignore_words_input_splits_commas_and_newlines() {
        let parsed = parse_ignore_words_input("ShadowFox, corpa\nLiddobot, ,  multi word \n");
        assert_eq!(parsed, vec!["ShadowFox", "corpa", "Liddobot", "multi word"]);
    }

    #[test]
    fn settings_inner_size_stretches_to_full_window() {
        let small =
            egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(460.0, 520.0));
        assert_eq!(settings_inner_size(small, 16), egui::vec2(428.0, 488.0));

        let wide =
            egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1920.0, 1080.0));
        assert_eq!(settings_inner_size(wide, 16), egui::vec2(1888.0, 1048.0));

        let tiny =
            egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(10.0, 10.0));
        assert_eq!(settings_inner_size(tiny, 16), egui::vec2(1.0, 1.0));
    }
}
