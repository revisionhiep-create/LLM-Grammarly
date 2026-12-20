use eframe::egui;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::config::{
    is_local_model_url, local_model_path, model_path_supports_rewrite_clarity,
    model_path_supports_wrong_word_fix, normalize_model_url, ComputeMode, DiffPopupDismiss,
    HotkeyBinding,
};
use crate::diff_popup::{
    build_paragraph_diffs, format_skipped_popup_message, format_token_limit_popup_message,
    DiffPopupHandle, PopupNoticeTone,
};
use crate::doc_review::DiffOp;
use crate::downloader::{download_model, DownloadProgress};
use crate::hotkey::{HotkeyController, HotkeyEvent};
use crate::llm::{LlmHandle, LoadInfo};
use crate::taskbar::{ShellBridge, TaskbarProgress};

#[derive(Debug, Clone)]
pub enum AppPhase {
    Off,
    Downloading {
        downloaded: u64,
        total: Option<u64>,
        speed_bps: f64,
        dest_display: String,
    },
    Loading,
    On {
        backend_desc: String,
    },
    Fixing {
        backend_desc: String,
    },
    Standby,
    Unloading,
}

impl AppPhase {
    pub fn is_on(&self) -> bool {
        matches!(self, AppPhase::On { .. } | AppPhase::Fixing { .. })
    }

    pub fn is_armed(&self) -> bool {
        matches!(
            self,
            AppPhase::On { .. } | AppPhase::Fixing { .. } | AppPhase::Standby
        )
    }

    pub fn is_busy(&self) -> bool {
        matches!(
            self,
            AppPhase::Downloading { .. }
                | AppPhase::Loading
                | AppPhase::Fixing { .. }
                | AppPhase::Unloading
        )
    }
}

pub const MAX_FIX_HISTORY: usize = 15;

#[derive(Debug, Clone)]
pub struct LastFixDiff {
    pub original: String,
    pub fixed: String,
    pub change_count: usize,
    pub elapsed_ms: u128,
    pub paragraphs: Vec<(usize, Vec<DiffOp>, usize)>,
    pub total_paragraphs: usize,
    pub is_rewrite: bool,
}

pub struct SharedState {
    pub phase: AppPhase,
    pub error: Option<String>,
    pub notice: String,
    pub active_model_path: Option<PathBuf>,
    pub active_compute_mode: Option<ComputeMode>,
    pub force_quit: bool,
    pub download_cancel: Option<Arc<AtomicBool>>,
    pub doc_review_cancel: Option<Arc<AtomicBool>>,
    pub picked_folder: Option<PathBuf>,
    pub hotkey_revert: Option<Option<HotkeyBinding>>,
    pub toggle_power_hotkey_revert: Option<Option<HotkeyBinding>>,
    pub rewrite_hotkey_revert: Option<Option<HotkeyBinding>>,
    pub wrong_words_sync: Option<bool>,
    pub fix_history: VecDeque<LastFixDiff>,
    pub fix_history_version: u64,
    pub open_last_fix_panel: bool,
    pub open_settings_panel: bool,
}

impl SharedState {
    pub fn push_fix_history(&mut self, entry: LastFixDiff) {
        self.fix_history.push_front(entry);
        while self.fix_history.len() > MAX_FIX_HISTORY {
            self.fix_history.pop_back();
        }
        self.fix_history_version = self.fix_history_version.wrapping_add(1);
    }

    pub fn clear_fix_history(&mut self) {
        self.fix_history = VecDeque::new();
        self.fix_history_version = self.fix_history_version.wrapping_add(1);
    }
}

impl Default for SharedState {
    fn default() -> Self {
        Self {
            phase: AppPhase::Off,
            error: None,
            notice: "Memory free".to_string(),
            active_model_path: None,
            active_compute_mode: None,
            force_quit: false,
            download_cancel: None,
            doc_review_cancel: None,
            picked_folder: None,
            hotkey_revert: None,
            toggle_power_hotkey_revert: None,
            rewrite_hotkey_revert: None,
            wrong_words_sync: None,
            fix_history: VecDeque::new(),
            fix_history_version: 0,
            open_last_fix_panel: false,
            open_settings_panel: false,
        }
    }
}

pub enum CtrlCmd {
    ToggleOnOff,
    TurnOn(String, PathBuf, ComputeMode),
    TurnOff,
    DownloadModel(String, PathBuf, ComputeMode),
    CancelDownload,
    UpdateHotkey(Option<HotkeyBinding>),
    UpdateTogglePowerHotkey(Option<HotkeyBinding>),
    UpdateRewriteHotkey(Option<HotkeyBinding>),
    UpdateIdleUnload(u32),
    ToggleWrongWords,
    OpenSettings,
    ShowWindow,
    OpenLastFixDiff,
    Quit,
    DownloadProgress {
        progress: DownloadProgress,
    },
    DownloadFinished {
        dest: PathBuf,
        compute_mode: ComputeMode,
        res: anyhow::Result<()>,
        turn_on_after: bool,
        restore_on_cancel: bool,
        prev_backend_desc: Option<String>,
    },
    LoadFinished {
        dest: PathBuf,
        compute_mode: ComputeMode,
        res: anyhow::Result<LoadInfo>,
    },
    Hotkey(HotkeyEvent),
    ShutdownController,
}

#[allow(clippy::too_many_arguments)]
fn should_disarm_hotkeys_for_download(phase: &AppPhase) -> bool {
    phase.is_armed()
}

fn format_hotkey_label(binding: Option<HotkeyBinding>) -> String {
    binding.map(|b| b.display_label()).unwrap_or_default()
}

fn format_ready_notice(
    backend_desc: &str,
    fix_hotkey: Option<HotkeyBinding>,
    rewrite_hotkey: Option<HotkeyBinding>,
) -> String {
    if let Some(hk) = fix_hotkey {
        format!("{backend_desc} · Ready ({})", hk.display_label())
    } else if let Some(rw) = rewrite_hotkey {
        format!("{backend_desc} · Ready (Rewrite: {})", rw.display_label())
    } else {
        format!("{backend_desc} · Ready (Fix hotkey unbound)")
    }
}

fn format_ready_notification(
    fix_hotkey: Option<HotkeyBinding>,
    rewrite_hotkey: Option<HotkeyBinding>,
) -> String {
    if let Some(hk) = fix_hotkey {
        format!("Ready ({}) · Highlight text or fix all", hk.display_label())
    } else if let Some(rw) = rewrite_hotkey {
        format!(
            "Ready (Rewrite: {}) · Fix hotkey unbound",
            rw.display_label()
        )
    } else {
        "Ready · Fix hotkey unbound (set one in Settings or use Review Docs)".to_string()
    }
}

fn format_standby_notice(
    fix_hotkey: Option<HotkeyBinding>,
    rewrite_hotkey: Option<HotkeyBinding>,
) -> String {
    if fix_hotkey.is_some() || rewrite_hotkey.is_some() {
        "Standby · Memory free (press hotkey to wake)".to_string()
    } else {
        "Standby · Memory free (Turn On in app to wake)".to_string()
    }
}

pub fn controller_loop(
    rx: Receiver<CtrlCmd>,
    tx: Sender<CtrlCmd>,
    state: Arc<Mutex<SharedState>>,
    shared_url: Arc<Mutex<String>>,
    shared_dir: Arc<Mutex<PathBuf>>,
    shared_compute_mode: Arc<Mutex<ComputeMode>>,
    shared_hotkey: Arc<Mutex<Option<HotkeyBinding>>>,
    initial_power_hotkey: Option<HotkeyBinding>,
    initial_rewrite_hotkey: Option<HotkeyBinding>,
    shared_fix_wrong_words: Arc<AtomicBool>,
    shared_model_supports_wrong_words: Arc<AtomicBool>,
    shared_model_supports_rewrite_clarity: Arc<AtomicBool>,
    shared_standby: Arc<AtomicBool>,
    shared_idle_unload_minutes: Arc<AtomicU32>,
    shared_show_notifications: Arc<AtomicBool>,
    shared_show_diff_popup: Arc<AtomicBool>,
    shared_diff_popup_dismiss: Arc<AtomicU32>,
    shared_dark_mode: Arc<AtomicBool>,
    doc_review_busy: Arc<AtomicBool>,
    mut llm: Arc<LlmHandle>,
    mut hotkey: HotkeyController,
    shell: Option<ShellBridge>,
    ctx: egui::Context,
) {
    let tx_expand = tx.clone();
    let ctx_expand = ctx.clone();
    let mut diff_popup = DiffPopupHandle::new(Arc::new(move || {
        let _ = tx_expand.send(CtrlCmd::OpenLastFixDiff);
        ctx_expand.request_repaint();
    }));
    let mut registered_hotkey = *shared_hotkey.lock().unwrap();
    let mut registered_rewrite_hotkey = initial_rewrite_hotkey;
    let mut registered_power_hotkey = initial_power_hotkey;
    if let Some(hk) = initial_power_hotkey {
        if let Err(e) = hotkey.set_toggle_power(Some(hk)) {
            registered_power_hotkey = None;
            let mut s = state.lock().unwrap();
            s.toggle_power_hotkey_revert = Some(None);
            s.error = Some(e.to_string());
        }
    }

    if let Some(sh) = shell.as_ref() {
        sh.sync_toggles(
            shared_fix_wrong_words.load(Ordering::Relaxed),
            shared_model_supports_wrong_words.load(Ordering::Relaxed),
        );
    }

    let mut fixing_pill_pending: Option<(Instant, isize, &'static str)> = None;
    let mut fixing_pill_visible = false;
    let mut last_activity = Instant::now();
    let mut pending_wake_reply: Option<Sender<anyhow::Result<()>>> = None;

    let sync_shell = |is_on: bool, is_busy: bool, progress: Option<TaskbarProgress>| {
        if let Some(sh) = shell.as_ref() {
            if let Some(p) = progress {
                sh.set_progress(p);
            }
            sh.sync_state(is_on, is_busy);
        }
        ctx.request_repaint();
    };

    let spawn_loader = |dest: PathBuf,
                        compute_mode: ComputeMode,
                        state: &Arc<Mutex<SharedState>>,
                        tx: &Sender<CtrlCmd>,
                        ctx: &egui::Context| {
        {
            let mut s = state.lock().unwrap();
            s.phase = AppPhase::Loading;
            s.error = None;
            s.notice = "Loading model...".to_string();
        }
        sync_shell(false, true, Some(TaskbarProgress::Indeterminate));

        let llm_c = Arc::clone(&llm);
        let tx_c = tx.clone();
        let ctx_c = ctx.clone();
        let dest_c = dest.clone();
        if thread::Builder::new()
            .name("model-loader".to_string())
            .spawn(move || {
                let res = llm_c.load(dest_c.clone(), compute_mode);
                let _ = tx_c.send(CtrlCmd::LoadFinished {
                    dest: dest_c,
                    compute_mode,
                    res,
                });
                ctx_c.request_repaint();
            })
            .is_err()
        {
            let _ = tx.send(CtrlCmd::LoadFinished {
                dest,
                compute_mode,
                res: Err(anyhow::anyhow!("Failed to spawn model loader thread")),
            });
            ctx.request_repaint();
        }
    };

    let start_normalized_download = |norm: String,
                                     storage_dir: PathBuf,
                                     compute_mode: ComputeMode,
                                     turn_on_after: bool,
                                     restore_on_cancel: bool,
                                     prev_backend_desc: Option<String>,
                                     state: &Arc<Mutex<SharedState>>,
                                     tx: &Sender<CtrlCmd>,
                                     ctx: &egui::Context| {
        let dest = local_model_path(&storage_dir, &norm);
        if dest.exists() {
            if turn_on_after {
                spawn_loader(dest, compute_mode, state, tx, ctx);
            } else {
                let mut s = state.lock().unwrap();
                s.notice = "Model already downloaded".to_string();
                s.error = None;
                ctx.request_repaint();
            }
            return;
        }
        if is_local_model_url(&norm) {
            let _ = tx.send(CtrlCmd::DownloadFinished {
                dest: dest.clone(),
                compute_mode,
                res: Err(anyhow::anyhow!(
                    "Local model file not found in storage folder: {}",
                    dest.display()
                )),
                turn_on_after,
                restore_on_cancel,
                prev_backend_desc,
            });
            return;
        }

        let cancel = Arc::new(AtomicBool::new(false));
        {
            let mut s = state.lock().unwrap();
            s.phase = AppPhase::Downloading {
                downloaded: 0,
                total: None,
                speed_bps: 0.0,
                dest_display: dest.to_string_lossy().into_owned(),
            };
            s.error = None;
            s.notice = "Downloading model from Hugging Face...".to_string();
            s.download_cancel = Some(Arc::clone(&cancel));
        }
        sync_shell(false, true, Some(TaskbarProgress::Indeterminate));

        let tx_c = tx.clone();
        let ctx_c = ctx.clone();
        let dest_err = dest.clone();
        let prev_backend_err = prev_backend_desc.clone();
        if thread::Builder::new()
            .name("model-downloader".to_string())
            .spawn(move || {
                let tx_prog = tx_c.clone();
                let ctx_prog = ctx_c.clone();
                let res = download_model(&norm, &dest, cancel, move |progress| {
                    let _ = tx_prog.send(CtrlCmd::DownloadProgress { progress });
                    ctx_prog.request_repaint();
                });
                let _ = tx_c.send(CtrlCmd::DownloadFinished {
                    dest,
                    compute_mode,
                    res,
                    turn_on_after,
                    restore_on_cancel,
                    prev_backend_desc,
                });
                ctx_c.request_repaint();
            })
            .is_err()
        {
            let _ = tx.send(CtrlCmd::DownloadFinished {
                dest: dest_err,
                compute_mode,
                res: Err(anyhow::anyhow!("Failed to spawn model downloader thread")),
                turn_on_after,
                restore_on_cancel,
                prev_backend_desc: prev_backend_err,
            });
            ctx.request_repaint();
        }
    };

    loop {
        let now = Instant::now();
        let idle_mins = shared_idle_unload_minutes.load(Ordering::Relaxed);
        let idle_deadline = if idle_mins > 0 {
            let is_idle_ready = matches!(state.lock().unwrap().phase, AppPhase::On { .. });
            if is_idle_ready {
                Some(last_activity + Duration::from_secs(u64::from(idle_mins) * 60))
            } else {
                None
            }
        } else {
            None
        };
        let next_deadline = match (fixing_pill_pending.map(|(t, _, _)| t), idle_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };

        let cmd = match next_deadline {
            Some(dl) => {
                let wait = dl.saturating_duration_since(now);
                match rx.recv_timeout(wait) {
                    Ok(c) => c,
                    Err(RecvTimeoutError::Timeout) => {
                        let now_t = Instant::now();
                        if let Some((pill_at, source_window, label)) = fixing_pill_pending {
                            if now_t >= pill_at {
                                fixing_pill_pending = None;
                                if shared_show_diff_popup.load(Ordering::Relaxed)
                                    && source_window != 0
                                {
                                    diff_popup.show_notice(
                                        PopupNoticeTone::Warning,
                                        label,
                                        "Working locally...",
                                        30_000,
                                        shared_dark_mode.load(Ordering::Relaxed),
                                        source_window,
                                        DiffPopupDismiss::Never,
                                    );
                                    fixing_pill_visible = true;
                                }
                            }
                        }
                        if let Some(idle_at) = idle_deadline {
                            if now_t >= idle_at {
                                if doc_review_busy.load(Ordering::Relaxed) {
                                    last_activity = now_t;
                                } else {
                                    let was_on = {
                                        let s = state.lock().unwrap();
                                        matches!(s.phase, AppPhase::On { .. })
                                    };
                                    if was_on {
                                        diff_popup.dismiss();
                                        fixing_pill_visible = false;
                                        llm.unload();
                                        shared_standby.store(true, Ordering::SeqCst);
                                        if let Some(sh) = shell.as_ref() {
                                            sh.set_standby(true);
                                        }
                                        {
                                            let mut s = state.lock().unwrap();
                                            s.phase = AppPhase::Standby;
                                            s.active_model_path = None;
                                            s.active_compute_mode = None;
                                            s.notice = format_standby_notice(
                                                registered_hotkey,
                                                registered_rewrite_hotkey,
                                            );
                                        }
                                        sync_shell(false, false, Some(TaskbarProgress::None));
                                    }
                                }
                            }
                        }
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
            None => match rx.recv() {
                Ok(c) => c,
                Err(_) => break,
            },
        };

        match cmd {
            CtrlCmd::ToggleOnOff => {
                if doc_review_busy.load(Ordering::Relaxed) {
                    state.lock().unwrap().notice =
                        "Wait for or cancel the active document review first".to_string();
                    ctx.request_repaint();
                    continue;
                }
                let (is_on, is_busy) = {
                    let s = state.lock().unwrap();
                    (s.phase.is_on(), s.phase.is_busy())
                };
                if is_busy {
                    continue;
                }
                if is_on {
                    let _ = tx.send(CtrlCmd::TurnOff);
                } else {
                    let url = shared_url.lock().unwrap().clone();
                    let dir = shared_dir.lock().unwrap().clone();
                    let compute_mode = *shared_compute_mode.lock().unwrap();
                    let _ = tx.send(CtrlCmd::TurnOn(url, dir, compute_mode));
                }
            }
            CtrlCmd::TurnOn(raw_url, storage_dir, compute_mode) => {
                let (can_start, was_standby) = {
                    let s = state.lock().unwrap();
                    (
                        matches!(s.phase, AppPhase::Off | AppPhase::Standby),
                        matches!(s.phase, AppPhase::Standby),
                    )
                };
                if !can_start {
                    continue;
                }
                let norm = match normalize_model_url(&raw_url) {
                    Ok(u) => u,
                    Err(e) => {
                        state.lock().unwrap().error = Some(e.to_string());
                        sync_shell(false, false, Some(TaskbarProgress::None));
                        continue;
                    }
                };
                if is_local_model_url(&norm) {
                    let dest = local_model_path(&storage_dir, &norm);
                    if !dest.exists() {
                        state.lock().unwrap().error = Some(format!(
                            "Local model file not found in storage folder: {}",
                            dest.display()
                        ));
                        sync_shell(false, false, Some(TaskbarProgress::None));
                        continue;
                    }
                }
                if was_standby {
                    hotkey.disable();
                }
                shared_standby.store(false, Ordering::SeqCst);
                if let Some(sh) = shell.as_ref() {
                    sh.set_standby(false);
                }
                start_normalized_download(
                    norm,
                    storage_dir,
                    compute_mode,
                    true,
                    false,
                    None,
                    &state,
                    &tx,
                    &ctx,
                );
            }
            CtrlCmd::TurnOff => {
                if doc_review_busy.load(Ordering::Relaxed) {
                    state.lock().unwrap().notice =
                        "Wait for or cancel the active document review first".to_string();
                    ctx.request_repaint();
                    continue;
                }
                let (should_off, was_standby) = {
                    let mut s = state.lock().unwrap();
                    if matches!(s.phase, AppPhase::Standby) {
                        s.phase = AppPhase::Unloading;
                        s.notice = "Turning off...".to_string();
                        (true, true)
                    } else if s.phase.is_on() {
                        s.phase = AppPhase::Unloading;
                        s.notice = "Unloading model...".to_string();
                        (true, false)
                    } else {
                        (false, false)
                    }
                };
                if !should_off {
                    continue;
                }
                fixing_pill_pending = None;
                fixing_pill_visible = false;
                if let Some(reply) = pending_wake_reply.take() {
                    let _ = reply.send(Err(anyhow::anyhow!("Cancelled")));
                }
                sync_shell(false, true, Some(TaskbarProgress::Indeterminate));

                diff_popup.dismiss();
                hotkey.disable();
                shared_standby.store(false, Ordering::SeqCst);
                if let Some(sh) = shell.as_ref() {
                    sh.set_standby(false);
                }
                if !was_standby {
                    llm.unload();
                }

                {
                    let mut s = state.lock().unwrap();
                    s.phase = AppPhase::Off;
                    s.active_model_path = None;
                    s.active_compute_mode = None;
                    s.notice = "Memory free".to_string();
                }
                sync_shell(false, false, Some(TaskbarProgress::None));
                if !was_standby && shared_show_notifications.load(Ordering::Relaxed) {
                    if let Some(sh) = shell.as_ref() {
                        sh.notify("LLM Grammarly — Off", "Turned off · Memory free", false);
                    }
                }
            }
            CtrlCmd::DownloadModel(raw_url, storage_dir, compute_mode) => {
                if doc_review_busy.load(Ordering::Relaxed) {
                    state.lock().unwrap().notice =
                        "Wait for or cancel the active document review first".to_string();
                    ctx.request_repaint();
                    continue;
                }
                let (is_on, is_armed, is_busy, prev_backend_desc) = {
                    let s = state.lock().unwrap();
                    let bd = match &s.phase {
                        AppPhase::On { backend_desc } | AppPhase::Fixing { backend_desc } => {
                            Some(backend_desc.clone())
                        }
                        _ => None,
                    };
                    (
                        s.phase.is_on(),
                        should_disarm_hotkeys_for_download(&s.phase),
                        s.phase.is_busy(),
                        bd,
                    )
                };
                if is_busy {
                    continue;
                }
                let norm = match normalize_model_url(&raw_url) {
                    Ok(u) => u,
                    Err(e) => {
                        state.lock().unwrap().error = Some(e.to_string());
                        ctx.request_repaint();
                        continue;
                    }
                };
                if is_local_model_url(&norm) {
                    let dest = local_model_path(&storage_dir, &norm);
                    if !dest.exists() {
                        state.lock().unwrap().error = Some(format!(
                            "Local model file not found in storage folder: {}",
                            dest.display()
                        ));
                        ctx.request_repaint();
                        continue;
                    }
                }
                if is_armed {
                    hotkey.disable();
                    shared_standby.store(false, Ordering::SeqCst);
                    if let Some(sh) = shell.as_ref() {
                        sh.set_standby(false);
                    }
                }
                start_normalized_download(
                    norm,
                    storage_dir,
                    compute_mode,
                    is_on,
                    is_on,
                    prev_backend_desc,
                    &state,
                    &tx,
                    &ctx,
                );
            }
            CtrlCmd::CancelDownload => {
                let cancel = state.lock().unwrap().download_cancel.clone();
                if let Some(c) = cancel {
                    c.store(true, Ordering::Relaxed);
                }
            }
            CtrlCmd::UpdateHotkey(new_binding) => {
                let (is_armed, is_on, is_busy) = {
                    let s = state.lock().unwrap();
                    (s.phase.is_armed(), s.phase.is_on(), s.phase.is_busy())
                };
                if is_armed {
                    match hotkey.enable(new_binding) {
                        Ok(()) => {
                            registered_hotkey = new_binding;
                            if let Some(sh) = shell.as_ref() {
                                sh.set_hotkey_label(format_hotkey_label(new_binding));
                            }
                            {
                                let mut s = state.lock().unwrap();
                                s.error = None;
                                match &s.phase {
                                    AppPhase::On { backend_desc }
                                    | AppPhase::Fixing { backend_desc } => {
                                        s.notice = format_ready_notice(
                                            backend_desc,
                                            new_binding,
                                            registered_rewrite_hotkey,
                                        );
                                    }
                                    AppPhase::Standby => {
                                        s.notice = format_standby_notice(
                                            new_binding,
                                            registered_rewrite_hotkey,
                                        );
                                    }
                                    _ => {}
                                }
                            }
                            sync_shell(is_on, is_busy, None);
                        }
                        Err(e) => {
                            let _ = hotkey.enable(registered_hotkey);
                            {
                                let mut s = state.lock().unwrap();
                                s.hotkey_revert = Some(registered_hotkey);
                                s.error = Some(e.to_string());
                            }
                            if let Some(sh) = shell.as_ref() {
                                sh.set_hotkey_label(format_hotkey_label(registered_hotkey));
                            }
                            sync_shell(is_on, is_busy, None);
                        }
                    }
                } else {
                    registered_hotkey = new_binding;
                    state.lock().unwrap().error = None;
                    if let Some(sh) = shell.as_ref() {
                        sh.set_hotkey_label(format_hotkey_label(new_binding));
                    }
                    sync_shell(false, is_busy, None);
                }
            }
            CtrlCmd::UpdateTogglePowerHotkey(next_binding) => {
                match hotkey.set_toggle_power(next_binding) {
                    Ok(()) => {
                        registered_power_hotkey = next_binding;
                        state.lock().unwrap().error = None;
                        ctx.request_repaint();
                    }
                    Err(e) => {
                        let _ = hotkey.set_toggle_power(registered_power_hotkey);
                        let mut s = state.lock().unwrap();
                        s.toggle_power_hotkey_revert = Some(registered_power_hotkey);
                        s.error = Some(e.to_string());
                        ctx.request_repaint();
                    }
                }
            }
            CtrlCmd::UpdateRewriteHotkey(next_binding) => {
                let is_armed = state.lock().unwrap().phase.is_armed();
                if is_armed {
                    match hotkey.set_rewrite(next_binding) {
                        Ok(()) => {
                            registered_rewrite_hotkey = next_binding;
                            {
                                let mut s = state.lock().unwrap();
                                s.error = None;
                                if registered_hotkey.is_none() {
                                    match &s.phase {
                                        AppPhase::On { backend_desc } => {
                                            s.notice = format_ready_notice(
                                                backend_desc,
                                                registered_hotkey,
                                                registered_rewrite_hotkey,
                                            );
                                        }
                                        AppPhase::Standby => {
                                            s.notice = format_standby_notice(
                                                registered_hotkey,
                                                registered_rewrite_hotkey,
                                            );
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            ctx.request_repaint();
                        }
                        Err(e) => {
                            let _ = hotkey.set_rewrite(registered_rewrite_hotkey);
                            let mut s = state.lock().unwrap();
                            s.rewrite_hotkey_revert = Some(registered_rewrite_hotkey);
                            s.error = Some(e.to_string());
                            ctx.request_repaint();
                        }
                    }
                } else {
                    registered_rewrite_hotkey = next_binding;
                    state.lock().unwrap().error = None;
                    ctx.request_repaint();
                }
            }
            CtrlCmd::UpdateIdleUnload(minutes) => {
                shared_idle_unload_minutes.store(minutes, Ordering::Relaxed);
                last_activity = Instant::now();
            }
            CtrlCmd::ToggleWrongWords => {
                if !shared_model_supports_wrong_words.load(Ordering::Relaxed) {
                    continue;
                }
                let next = !shared_fix_wrong_words.load(Ordering::Relaxed);
                shared_fix_wrong_words.store(next, Ordering::Relaxed);
                if let Some(sh) = shell.as_ref() {
                    sh.sync_toggles(next, true);
                }
                {
                    let mut s = state.lock().unwrap();
                    s.wrong_words_sync = Some(next);
                    let mode_msg = if next {
                        "Fix wrong words (context) on"
                    } else {
                        "Fix wrong words (context) off"
                    };
                    s.notice = match &s.phase {
                        AppPhase::On { backend_desc } | AppPhase::Fixing { backend_desc } => {
                            format!("{backend_desc} · {mode_msg}")
                        }
                        AppPhase::Standby => format!("Standby · {mode_msg}"),
                        AppPhase::Off => format!("{mode_msg} · Memory free"),
                        _ => mode_msg.to_string(),
                    };
                }
                ctx.request_repaint();
            }
            CtrlCmd::OpenSettings => {
                state.lock().unwrap().open_settings_panel = true;
                if let Some(sh) = shell.as_ref() {
                    sh.show_window();
                }
                ctx.request_repaint();
            }
            CtrlCmd::DownloadProgress { progress } => {
                {
                    let mut s = state.lock().unwrap();
                    if let AppPhase::Downloading {
                        downloaded,
                        total,
                        speed_bps,
                        ..
                    } = &mut s.phase
                    {
                        *downloaded = progress.downloaded;
                        *total = progress.total;
                        *speed_bps = progress.speed_bps;
                    }
                }
                if let Some(sh) = shell.as_ref() {
                    let tb = match progress.total {
                        Some(tot) if tot > 0 => TaskbarProgress::Determinate {
                            current: progress.downloaded,
                            total: tot,
                        },
                        _ => TaskbarProgress::Indeterminate,
                    };
                    sh.set_progress(tb);
                }
            }
            CtrlCmd::DownloadFinished {
                dest,
                compute_mode,
                res,
                turn_on_after,
                restore_on_cancel,
                prev_backend_desc,
            } => {
                {
                    let mut s = state.lock().unwrap();
                    s.download_cancel = None;
                }
                if state.lock().unwrap().force_quit {
                    continue;
                }
                match res {
                    Ok(()) => {
                        if turn_on_after {
                            spawn_loader(dest, compute_mode, &state, &tx, &ctx);
                        } else {
                            {
                                let mut s = state.lock().unwrap();
                                s.phase = AppPhase::Off;
                                s.error = None;
                                s.notice = "Model downloaded and ready".to_string();
                            }
                            sync_shell(false, false, Some(TaskbarProgress::None));
                        }
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        let was_cancelled = msg.contains("cancelled");
                        let active_hk = *shared_hotkey.lock().unwrap();
                        if restore_on_cancel {
                            let active_path = state.lock().unwrap().active_model_path.clone();
                            if active_path.is_some() {
                                match hotkey.enable(active_hk) {
                                    Ok(()) => {
                                        registered_hotkey = active_hk;
                                        if let Some(rb) = registered_rewrite_hotkey {
                                            let _ = hotkey.set_rewrite(Some(rb));
                                        }
                                        {
                                            let mut s = state.lock().unwrap();
                                            let backend_desc = prev_backend_desc
                                                .unwrap_or_else(|| "CPU".to_string());
                                            s.phase = AppPhase::On {
                                                backend_desc: backend_desc.clone(),
                                            };
                                            if was_cancelled {
                                                s.notice = "Download cancelled".to_string();
                                            } else {
                                                s.notice = format_ready_notice(
                                                    &backend_desc,
                                                    active_hk,
                                                    registered_rewrite_hotkey,
                                                );
                                                s.error = Some(msg);
                                            }
                                        }
                                        sync_shell(true, false, Some(TaskbarProgress::None));
                                        continue;
                                    }
                                    Err(_) => {
                                        llm.unload();
                                    }
                                }
                            }
                        }
                        {
                            let mut s = state.lock().unwrap();
                            s.phase = AppPhase::Off;
                            s.active_model_path = None;
                            s.active_compute_mode = None;
                            if was_cancelled {
                                s.notice = "Download paused · Memory free".to_string();
                            } else {
                                s.error = Some(msg);
                                s.notice = "Memory free".to_string();
                            }
                        }
                        sync_shell(false, false, Some(TaskbarProgress::None));
                    }
                }
            }
            CtrlCmd::LoadFinished {
                dest,
                compute_mode,
                res,
            } => {
                let wake_reply = pending_wake_reply.take();
                if state.lock().unwrap().force_quit {
                    if let Some(r) = wake_reply {
                        let _ = r.send(Err(anyhow::anyhow!("App is quitting")));
                    }
                    llm.unload();
                    continue;
                }
                let active_hk = *shared_hotkey.lock().unwrap();
                match res {
                    Ok(info) => match hotkey.enable(active_hk) {
                        Ok(()) => {
                            registered_hotkey = active_hk;
                            shared_standby.store(false, Ordering::SeqCst);
                            last_activity = Instant::now();
                            if let Some(sh) = shell.as_ref() {
                                sh.set_hotkey_label(format_hotkey_label(active_hk));
                                sh.set_standby(false);
                            }
                            let supports_wrong = model_path_supports_wrong_word_fix(&dest);
                            let supports_rewrite = model_path_supports_rewrite_clarity(&dest);
                            shared_model_supports_wrong_words
                                .store(supports_wrong, Ordering::Relaxed);
                            shared_model_supports_rewrite_clarity
                                .store(supports_rewrite, Ordering::Relaxed);
                            if let Some(sh) = shell.as_ref() {
                                sh.sync_toggles(
                                    shared_fix_wrong_words.load(Ordering::Relaxed),
                                    supports_wrong,
                                );
                            }
                            let mut rewrite_err: Option<String> = None;
                            if let Some(rb) = registered_rewrite_hotkey {
                                if let Err(e) = hotkey.set_rewrite(Some(rb)) {
                                    registered_rewrite_hotkey = None;
                                    rewrite_err = Some(e.to_string());
                                }
                            } else {
                                let _ = hotkey.set_rewrite(None);
                            }
                            {
                                let mut s = state.lock().unwrap();
                                s.phase = AppPhase::On {
                                    backend_desc: info.backend_desc.clone(),
                                };
                                s.active_model_path = Some(dest);
                                s.active_compute_mode = Some(compute_mode);
                                if let Some(re) = rewrite_err {
                                    s.rewrite_hotkey_revert = Some(None);
                                    s.error = Some(re);
                                } else {
                                    s.error = None;
                                }
                                s.notice = format_ready_notice(
                                    &info.backend_desc,
                                    active_hk,
                                    registered_rewrite_hotkey,
                                );
                            }
                            sync_shell(true, false, Some(TaskbarProgress::None));
                            if let Some(r) = wake_reply {
                                let _ = r.send(Ok(()));
                            } else if shared_show_notifications.load(Ordering::Relaxed) {
                                if let Some(sh) = shell.as_ref() {
                                    sh.notify(
                                        "LLM Grammarly — On",
                                        format_ready_notification(
                                            active_hk,
                                            registered_rewrite_hotkey,
                                        ),
                                        true,
                                    );
                                }
                            }
                        }
                        Err(e) => {
                            llm.unload();
                            shared_standby.store(false, Ordering::SeqCst);
                            if std::mem::take(&mut fixing_pill_visible) {
                                diff_popup.dismiss();
                            }
                            if let Some(sh) = shell.as_ref() {
                                sh.set_standby(false);
                            }
                            let msg = e.to_string();
                            {
                                let mut s = state.lock().unwrap();
                                s.phase = AppPhase::Off;
                                s.active_model_path = None;
                                s.active_compute_mode = None;
                                s.error = Some(msg.clone());
                                s.notice = "Memory free".to_string();
                            }
                            if let Some(r) = wake_reply {
                                let _ = r.send(Err(anyhow::anyhow!(msg)));
                            }
                            sync_shell(false, false, Some(TaskbarProgress::None));
                        }
                    },
                    Err(e) => {
                        shared_standby.store(false, Ordering::SeqCst);
                        if std::mem::take(&mut fixing_pill_visible) {
                            diff_popup.dismiss();
                        }
                        if let Some(sh) = shell.as_ref() {
                            sh.set_standby(false);
                        }
                        let msg = e.to_string();
                        {
                            let mut s = state.lock().unwrap();
                            s.phase = AppPhase::Off;
                            s.active_model_path = None;
                            s.active_compute_mode = None;
                            s.error = Some(msg.clone());
                            s.notice = "Memory free".to_string();
                        }
                        if let Some(r) = wake_reply {
                            let _ = r.send(Err(anyhow::anyhow!(msg)));
                        }
                        sync_shell(false, false, Some(TaskbarProgress::None));
                    }
                }
            }
            CtrlCmd::Hotkey(evt) => match evt {
                HotkeyEvent::WakeRequested {
                    source_window,
                    reply,
                } => {
                    let is_standby = matches!(state.lock().unwrap().phase, AppPhase::Standby);
                    let is_on = state.lock().unwrap().phase.is_on();
                    if is_on {
                        let _ = reply.send(Ok(()));
                    } else if is_standby {
                        let raw_url = shared_url.lock().unwrap().clone();
                        let storage_dir = shared_dir.lock().unwrap().clone();
                        let compute_mode = *shared_compute_mode.lock().unwrap();
                        let dest = normalize_model_url(&raw_url)
                            .ok()
                            .map(|u| local_model_path(&storage_dir, &u));
                        match dest {
                            Some(path) if path.exists() => {
                                if let Some(prev) = pending_wake_reply.take() {
                                    let _ = prev.send(Err(anyhow::anyhow!("Superseded")));
                                }
                                pending_wake_reply = Some(reply);
                                if shared_show_diff_popup.load(Ordering::Relaxed)
                                    && source_window != 0
                                {
                                    diff_popup.show_notice(
                                        PopupNoticeTone::Warning,
                                        "Waking model...",
                                        "Reloading local AI from standby...",
                                        30_000,
                                        shared_dark_mode.load(Ordering::Relaxed),
                                        source_window,
                                        DiffPopupDismiss::Never,
                                    );
                                    fixing_pill_visible = true;
                                }
                                spawn_loader(path, compute_mode, &state, &tx, &ctx);
                            }
                            _ => {
                                shared_standby.store(false, Ordering::SeqCst);
                                if let Some(sh) = shell.as_ref() {
                                    sh.set_standby(false);
                                }
                                hotkey.disable();
                                {
                                    let mut s = state.lock().unwrap();
                                    s.phase = AppPhase::Off;
                                    s.notice = "Memory free".to_string();
                                }
                                sync_shell(false, false, Some(TaskbarProgress::None));
                                let _ = reply.send(Err(anyhow::anyhow!(
                                    "Cached model file not found to wake from standby"
                                )));
                            }
                        }
                    } else {
                        let _ = reply.send(Err(anyhow::anyhow!("Model is turned off")));
                    }
                }
                HotkeyEvent::FixingStarted {
                    source_window,
                    is_rewrite,
                } => {
                    last_activity = Instant::now();
                    if fixing_pill_visible {
                        fixing_pill_visible = false;
                    }
                    diff_popup.dismiss();
                    if source_window != 0 && shared_show_diff_popup.load(Ordering::Relaxed) {
                        let label = if is_rewrite {
                            "Rewriting..."
                        } else {
                            "Fixing..."
                        };
                        fixing_pill_pending =
                            Some((Instant::now() + Duration::from_millis(350), source_window, label));
                    } else {
                        fixing_pill_pending = None;
                    }
                    let updated = {
                        let mut s = state.lock().unwrap();
                        if let AppPhase::On { backend_desc } = &s.phase {
                            s.phase = AppPhase::Fixing {
                                backend_desc: backend_desc.clone(),
                            };
                            s.notice = if is_rewrite {
                                "Rewriting text...".to_string()
                            } else {
                                "Fixing text...".to_string()
                            };
                            true
                        } else {
                            false
                        }
                    };
                    if updated {
                        sync_shell(true, true, Some(TaskbarProgress::Indeterminate));
                    }
                }
                HotkeyEvent::FixSucceeded {
                    elapsed_ms,
                    changed,
                    original,
                    fixed,
                    source_window,
                    is_rewrite,
                } => {
                    last_activity = Instant::now();
                    fixing_pill_pending = None;
                    let had_pill = std::mem::take(&mut fixing_pill_visible);
                    let updated = {
                        let mut s = state.lock().unwrap();
                        let backend_desc = match &s.phase {
                            AppPhase::Fixing { backend_desc } | AppPhase::On { backend_desc } => {
                                Some(backend_desc.clone())
                            }
                            _ => None,
                        };
                        if let Some(backend_desc) = backend_desc {
                            s.phase = AppPhase::On {
                                backend_desc: backend_desc.clone(),
                            };
                            let secs = (elapsed_ms as f64) / 1000.0;
                            s.notice = if changed {
                                if is_rewrite {
                                    format!("{backend_desc} · Rewritten in {secs:.2}s")
                                } else {
                                    format!("{backend_desc} · Fixed in {secs:.2}s")
                                }
                            } else {
                                format!("{backend_desc} · No changes needed ({secs:.2}s)")
                            };
                            true
                        } else {
                            false
                        }
                    };
                    if updated {
                        sync_shell(true, false, Some(TaskbarProgress::None));
                    }
                    let show_popup = shared_show_diff_popup.load(Ordering::Relaxed);
                    let dismiss_mode = DiffPopupDismiss::from_encoded_u32(
                        shared_diff_popup_dismiss.load(Ordering::Relaxed),
                    );
                    let dark_mode = shared_dark_mode.load(Ordering::Relaxed);
                    let mut showed_replacement = false;
                    if changed {
                        if let (Some(orig), Some(fix)) = (original, fixed) {
                            let (paragraphs, total_paragraphs, change_count) =
                                build_paragraph_diffs(&orig, &fix);
                            if !paragraphs.is_empty() {
                                state.lock().unwrap().push_fix_history(LastFixDiff {
                                    original: orig.clone(),
                                    fixed: fix.clone(),
                                    change_count,
                                    elapsed_ms,
                                    paragraphs,
                                    total_paragraphs,
                                    is_rewrite,
                                });
                                if show_popup {
                                    diff_popup.show(
                                        orig,
                                        fix,
                                        dark_mode,
                                        source_window,
                                        dismiss_mode,
                                    );
                                    showed_replacement = true;
                                }
                            } else if show_popup && source_window != 0 {
                                diff_popup.show_notice(
                                    PopupNoticeTone::Success,
                                    "Minor spacing adjusted",
                                    "Only whitespace was adjusted · Cmd+Z to undo",
                                    3500,
                                    dark_mode,
                                    source_window,
                                    dismiss_mode,
                                );
                                showed_replacement = true;
                            }
                        }
                    } else if show_popup && source_window != 0 {
                        diff_popup.show_notice(
                            PopupNoticeTone::Success,
                            "No changes needed",
                            "Grammar and spelling already look good.",
                            3500,
                            dark_mode,
                            source_window,
                            dismiss_mode,
                        );
                        showed_replacement = true;
                    }
                    if had_pill && !showed_replacement {
                        diff_popup.dismiss();
                    }
                }
                HotkeyEvent::FixCopiedToClipboard {
                    elapsed_ms,
                    original,
                    fixed,
                    is_rewrite,
                } => {
                    last_activity = Instant::now();
                    fixing_pill_pending = None;
                    if std::mem::take(&mut fixing_pill_visible) {
                        diff_popup.dismiss();
                    }
                    if let (Some(orig), Some(fix)) = (original, fixed) {
                        let (paragraphs, total_paragraphs, change_count) =
                            build_paragraph_diffs(&orig, &fix);
                        if !paragraphs.is_empty() {
                            state.lock().unwrap().push_fix_history(LastFixDiff {
                                original: orig,
                                fixed: fix,
                                change_count,
                                elapsed_ms,
                                paragraphs,
                                total_paragraphs,
                                is_rewrite,
                            });
                        }
                    }
                    let updated = {
                        let mut s = state.lock().unwrap();
                        let backend_desc = match &s.phase {
                            AppPhase::Fixing { backend_desc } | AppPhase::On { backend_desc } => {
                                Some(backend_desc.clone())
                            }
                            _ => None,
                        };
                        if let Some(backend_desc) = backend_desc {
                            s.phase = AppPhase::On {
                                backend_desc: backend_desc.clone(),
                            };
                            let secs = (elapsed_ms as f64) / 1000.0;
                            s.notice = format!(
                                "{backend_desc} · Copied fix to clipboard ({secs:.2}s — window changed)"
                            );
                            true
                        } else {
                            false
                        }
                    };
                    if updated {
                        sync_shell(true, false, Some(TaskbarProgress::None));
                    }
                    if shared_show_notifications.load(Ordering::Relaxed) {
                        if let Some(sh) = shell.as_ref() {
                            sh.notify(
                                "LLM Grammarly — Fix Ready",
                                "Window changed — corrected text copied to clipboard",
                                true,
                            );
                        }
                    }
                }
                HotkeyEvent::FixSkipped {
                    elapsed_ms,
                    reason,
                    source_window,
                } => {
                    last_activity = Instant::now();
                    fixing_pill_pending = None;
                    let had_pill = std::mem::take(&mut fixing_pill_visible);
                    let updated = {
                        let mut s = state.lock().unwrap();
                        let backend_desc = match &s.phase {
                            AppPhase::Fixing { backend_desc } | AppPhase::On { backend_desc } => {
                                Some(backend_desc.clone())
                            }
                            _ => None,
                        };
                        if let Some(backend_desc) = backend_desc {
                            s.phase = AppPhase::On {
                                backend_desc: backend_desc.clone(),
                            };
                            let secs = (elapsed_ms as f64) / 1000.0;
                            s.notice = format!(
                                "{backend_desc} · Kept original text ({reason}, {secs:.2}s)"
                            );
                            true
                        } else {
                            false
                        }
                    };
                    if updated {
                        sync_shell(true, false, Some(TaskbarProgress::None));
                    }
                    if source_window != 0 {
                        let (title, body) = format_skipped_popup_message(reason);
                        let dismiss_mode = DiffPopupDismiss::from_encoded_u32(
                            shared_diff_popup_dismiss.load(Ordering::Relaxed),
                        );
                        diff_popup.show_notice(
                            PopupNoticeTone::Warning,
                            title,
                            body,
                            6000,
                            shared_dark_mode.load(Ordering::Relaxed),
                            source_window,
                            dismiss_mode,
                        );
                    } else if had_pill {
                        diff_popup.dismiss();
                    }
                    if shared_show_notifications.load(Ordering::Relaxed) {
                        if let Some(sh) = shell.as_ref() {
                            sh.notify(
                                "LLM Grammarly — Kept Original",
                                format!("Skipped unexpected model output ({reason})"),
                                true,
                            );
                        }
                    }
                }
                HotkeyEvent::FixTokenLimit {
                    kind,
                    input_tokens,
                    max_input_tokens,
                    highlighted_only,
                    source_window,
                } => {
                    last_activity = Instant::now();
                    fixing_pill_pending = None;
                    let had_pill = std::mem::take(&mut fixing_pill_visible);
                    let (title, body) = format_token_limit_popup_message(
                        kind,
                        input_tokens,
                        max_input_tokens,
                        highlighted_only,
                    );
                    let updated = {
                        let mut s = state.lock().unwrap();
                        if s.phase.is_on() {
                            if let AppPhase::Fixing { backend_desc } = &s.phase {
                                s.phase = AppPhase::On {
                                    backend_desc: backend_desc.clone(),
                                };
                            }
                            let backend_desc = match &s.phase {
                                AppPhase::On { backend_desc } => backend_desc.clone(),
                                _ => "Model".to_string(),
                            };
                            s.notice = format!("{backend_desc} · {title}");
                            s.error = Some(format!("{title}. {body}"));
                            true
                        } else {
                            false
                        }
                    };
                    if updated {
                        sync_shell(true, false, Some(TaskbarProgress::None));
                    }
                    if source_window != 0 {
                        let dismiss_mode = DiffPopupDismiss::from_encoded_u32(
                            shared_diff_popup_dismiss.load(Ordering::Relaxed),
                        );
                        diff_popup.show_notice(
                            PopupNoticeTone::Warning,
                            title,
                            body,
                            6500,
                            shared_dark_mode.load(Ordering::Relaxed),
                            source_window,
                            dismiss_mode,
                        );
                    } else {
                        if had_pill {
                            diff_popup.dismiss();
                        }
                        if shared_show_notifications.load(Ordering::Relaxed) {
                            if let Some(sh) = shell.as_ref() {
                                sh.notify("LLM Grammarly — Text Too Long", body, true);
                            }
                        }
                    }
                }
                HotkeyEvent::FixProtectedImages => {
                    last_activity = Instant::now();
                    fixing_pill_pending = None;
                    if std::mem::take(&mut fixing_pill_visible) {
                        diff_popup.dismiss();
                    }
                    let updated = {
                        let mut s = state.lock().unwrap();
                        if s.phase.is_on() {
                            if let AppPhase::Fixing { backend_desc } = &s.phase {
                                s.phase = AppPhase::On {
                                    backend_desc: backend_desc.clone(),
                                };
                            }
                            let backend_desc = match &s.phase {
                                AppPhase::On { backend_desc } => backend_desc.clone(),
                                _ => "Model".to_string(),
                            };
                            s.notice = format!(
                                "{backend_desc} · Protected image(s) — highlight only the text and press hotkey"
                            );
                            true
                        } else {
                            false
                        }
                    };
                    if updated {
                        sync_shell(true, false, Some(TaskbarProgress::None));
                    }
                    if shared_show_notifications.load(Ordering::Relaxed) {
                        if let Some(sh) = shell.as_ref() {
                            sh.notify(
                                "LLM Grammarly — Protected Images",
                                "Selection includes an image — skipped replace. Highlight only the text around images and press your hotkey.",
                                true,
                            );
                        }
                    }
                }
                HotkeyEvent::FixNotice(msg) => {
                    last_activity = Instant::now();
                    fixing_pill_pending = None;
                    if std::mem::take(&mut fixing_pill_visible) {
                        diff_popup.dismiss();
                    }
                    let updated = {
                        let mut s = state.lock().unwrap();
                        if s.phase.is_armed() {
                            if let AppPhase::Fixing { backend_desc } = &s.phase {
                                s.phase = AppPhase::On {
                                    backend_desc: backend_desc.clone(),
                                };
                            }
                            s.notice = msg;
                            true
                        } else {
                            false
                        }
                    };
                    if updated {
                        let is_on = state.lock().unwrap().phase.is_on();
                        sync_shell(is_on, false, Some(TaskbarProgress::None));
                    }
                }
                HotkeyEvent::FixError(err) => {
                    last_activity = Instant::now();
                    fixing_pill_pending = None;
                    if std::mem::take(&mut fixing_pill_visible) {
                        diff_popup.dismiss();
                    }
                    let updated = {
                        let mut s = state.lock().unwrap();
                        if s.phase.is_armed() {
                            if let AppPhase::Fixing { backend_desc } = &s.phase {
                                s.phase = AppPhase::On {
                                    backend_desc: backend_desc.clone(),
                                };
                            }
                            let prefix = match &s.phase {
                                AppPhase::On { backend_desc } => backend_desc.as_str(),
                                AppPhase::Standby => "Standby",
                                _ => "Model",
                            };
                            s.notice = format!("{prefix} · Fix failed");
                            s.error = Some(err);
                            true
                        } else {
                            false
                        }
                    };
                    if updated {
                        let is_on = state.lock().unwrap().phase.is_on();
                        sync_shell(is_on, false, Some(TaskbarProgress::None));
                    }
                }
                HotkeyEvent::TogglePowerRequested => {
                    let _ = tx.send(CtrlCmd::ToggleOnOff);
                }
            },
            CtrlCmd::ShowWindow => {
                if let Some(sh) = shell.as_ref() {
                    sh.show_window();
                }
            }
            CtrlCmd::OpenLastFixDiff => {
                state.lock().unwrap().open_last_fix_panel = true;
                if let Some(sh) = shell.as_ref() {
                    sh.show_window();
                }
                ctx.request_repaint();
            }
            CtrlCmd::Quit => {
                if let Some(r) = pending_wake_reply.take() {
                    let _ = r.send(Err(anyhow::anyhow!("App is quitting")));
                }
                {
                    let mut s = state.lock().unwrap();
                    s.force_quit = true;
                    if let Some(c) = s.download_cancel.as_ref() {
                        c.store(true, Ordering::Relaxed);
                    }
                    if let Some(c) = s.doc_review_cancel.as_ref() {
                        c.store(true, Ordering::Relaxed);
                    }
                }
                diff_popup.dismiss();
                hotkey.disable();
                shared_standby.store(false, Ordering::SeqCst);
                llm.unload();
                if let Some(sh) = shell.as_ref() {
                    sh.set_progress(TaskbarProgress::None);
                    sh.request_close_window();
                }
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                ctx.request_repaint();
                break;
            }
            CtrlCmd::ShutdownController => {
                if let Some(r) = pending_wake_reply.take() {
                    let _ = r.send(Err(anyhow::anyhow!("App is shutting down")));
                }
                {
                    let mut s = state.lock().unwrap();
                    s.force_quit = true;
                    if let Some(c) = s.download_cancel.as_ref() {
                        c.store(true, Ordering::Relaxed);
                    }
                    if let Some(c) = s.doc_review_cancel.as_ref() {
                        c.store(true, Ordering::Relaxed);
                    }
                }
                diff_popup.dismiss();
                hotkey.disable();
                shared_standby.store(false, Ordering::SeqCst);
                llm.unload();
                break;
            }
        }
    }

    diff_popup.shutdown();
    hotkey.shutdown();
    if let Some(llm_mut) = Arc::get_mut(&mut llm) {
        llm_mut.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_disarm_hotkeys_for_download_covers_armed_and_standby_phases() {
        assert!(!should_disarm_hotkeys_for_download(&AppPhase::Off));
        assert!(should_disarm_hotkeys_for_download(&AppPhase::Standby));
        assert!(should_disarm_hotkeys_for_download(&AppPhase::On {
            backend_desc: "CPU".to_string()
        }));
    }

    #[test]
    fn fix_history_caps_at_max_and_clears_cleanly() {
        let mut s = SharedState::default();
        for i in 0..20 {
            s.push_fix_history(LastFixDiff {
                original: format!("orig {i}"),
                fixed: format!("fixed {i}"),
                change_count: 1,
                elapsed_ms: 10,
                paragraphs: Vec::new(),
                total_paragraphs: 1,
                is_rewrite: false,
            });
        }
        assert_eq!(s.fix_history.len(), MAX_FIX_HISTORY);
        assert_eq!(s.fix_history.front().unwrap().original, "orig 19");
        assert_eq!(s.fix_history_version, 20);

        s.clear_fix_history();
        assert!(s.fix_history.is_empty());
        assert_eq!(s.fix_history.capacity(), 0);
        assert_eq!(s.fix_history_version, 21);
    }

    #[test]
    fn hotkey_status_formatting_handles_bound_and_unbound_fix_hotkey() {
        let fix = HotkeyBinding::default();
        let rewrite = HotkeyBinding {
            ctrl: true,
            alt: false,
            shift: true,
            win: false,
            vk: 0x52,
        };

        assert_eq!(format_hotkey_label(Some(fix)), fix.display_label());
        assert_eq!(format_hotkey_label(None), "");

        assert_eq!(
            format_ready_notice("CPU", Some(fix), None),
            format!("CPU · Ready ({})", fix.display_label())
        );
        assert_eq!(
            format_ready_notice("CPU", None, Some(rewrite)),
            format!("CPU · Ready (Rewrite: {})", rewrite.display_label())
        );
        assert_eq!(
            format_ready_notice("CPU", None, None),
            "CPU · Ready (Fix hotkey unbound)"
        );

        assert_eq!(
            format_ready_notification(Some(fix), None),
            format!("Ready ({}) · Highlight text or fix all", fix.display_label())
        );
        assert!(format_ready_notification(None, Some(rewrite)).contains(&rewrite.display_label()));
        assert!(format_ready_notification(None, None).contains("Fix hotkey unbound"));

        assert!(format_standby_notice(Some(fix), None).contains("press hotkey"));
        assert!(format_standby_notice(None, Some(rewrite)).contains("press hotkey"));
        assert!(format_standby_notice(None, None).contains("Turn On in app"));
    }
}
