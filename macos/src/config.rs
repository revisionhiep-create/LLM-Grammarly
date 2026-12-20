use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

pub const DEFAULT_MODEL_URL: &str = "https://huggingface.co/HauhauCS/Qwen3.5-4B-Uncensored-HauhauCS-Aggressive/resolve/main/Qwen3.5-4B-Uncensored-HauhauCS-Aggressive-Q4_K_M.gguf";
pub const GEMMA_4_E2B_MODEL_URL: &str = "https://huggingface.co/unsloth/gemma-4-E2B-it-GGUF/resolve/main/gemma-4-E2B-it-Q4_K_M.gguf";
pub const CPU_STRONG_MODEL_URL: &str = "https://huggingface.co/HauhauCS/Qwen3.5-2B-Uncensored-HauhauCS-Aggressive/resolve/main/Qwen3.5-2B-Uncensored-HauhauCS-Aggressive-Q4_K_M.gguf";
pub const CPU_WEAK_MODEL_URL: &str = "https://huggingface.co/unsloth/Qwen3.5-0.8B-GGUF/resolve/main/Qwen3.5-0.8B-Q8_0.gguf";
pub const LOCAL_MODEL_URL_PREFIX: &str = "local://";
pub const DEFAULT_BACKUP_KEEP_COUNT: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputeMode {
    #[default]
    Auto,
    Cpu,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelTier {
    BestQuality,
    BalancedCpu,
    UltraLight,
}

impl ModelTier {
    pub const fn label(self) -> &'static str {
        match self {
            Self::BestQuality => "Best Quality",
            Self::BalancedCpu => "Balanced CPU",
            Self::UltraLight => "Ultra-Light CPU",
        }
    }

    pub const fn subtitle(self) -> &'static str {
        match self {
            Self::BestQuality => "GPU or fast CPU",
            Self::BalancedCpu => "Fast everyday CPU / iGPU",
            Self::UltraLight => "Older or low-RAM CPU",
        }
    }
}

pub const MODEL_TIERS: [ModelTier; 3] = [
    ModelTier::BestQuality,
    ModelTier::BalancedCpu,
    ModelTier::UltraLight,
];

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelPreset {
    pub key: &'static str,
    pub name: &'static str,
    pub label: &'static str,
    pub tier: ModelTier,
    pub size_label: &'static str,
    pub summary: &'static str,
    pub tagline: &'static str,
    pub tooltip: &'static str,
    pub url: &'static str,
    pub is_uncensored: bool,
    pub is_default: bool,
    pub supports_wrong_words: bool,
    pub supports_rewrite_clarity: bool,
}

pub const MODEL_PRESETS: [ModelPreset; 4] = [
    ModelPreset {
        key: "qwen35-4b",
        name: "Qwen3.5-4B",
        label: "Qwen3.5-4B",
        tier: ModelTier::BestQuality,
        size_label: "2.5 GB",
        summary: "Qwen3.5-4B Uncensored, ~2.5 GB",
        tagline: "Sharpest subtle errors & uncensored edits (GPU / fast CPU)",
        tooltip: "Qwen3.5-4B Uncensored Q4_K_M (~2.52 GB) — Default model with the strongest accuracy across grammar, wrong-word slips, and clarity rewrites",
        url: DEFAULT_MODEL_URL,
        is_uncensored: true,
        is_default: true,
        supports_wrong_words: true,
        supports_rewrite_clarity: true,
    },
    ModelPreset {
        key: "gemma-4-e2b",
        name: "Gemma 4 E2B",
        label: "Gemma 4 E2B",
        tier: ModelTier::BalancedCpu,
        size_label: "2.9 GB",
        summary: "Gemma 4 E2B, ~2.9 GB",
        tagline: "Natural everyday clarity, email flow & fast CPU speed",
        tooltip: "Google Gemma 4 E2B Q4_K_M (~2.89 GB) — Fast on-device CPU throughput with natural-sounding clarity & email rewrites",
        url: GEMMA_4_E2B_MODEL_URL,
        is_uncensored: false,
        is_default: false,
        supports_wrong_words: true,
        supports_rewrite_clarity: true,
    },
    ModelPreset {
        key: "qwen35-2b",
        name: "Qwen3.5-2B",
        label: "Qwen3.5-2B",
        tier: ModelTier::BalancedCpu,
        size_label: "1.2 GB",
        summary: "Qwen3.5-2B Uncensored, ~1.2 GB",
        tagline: "Compact 2B uncensored model for fast CPU / iGPU",
        tooltip: "Qwen3.5-2B Uncensored Q4_K_M (~1.21 GB) — Low memory footprint with full grammar, wrong-word, and rewrite support",
        url: CPU_STRONG_MODEL_URL,
        is_uncensored: true,
        is_default: false,
        supports_wrong_words: true,
        supports_rewrite_clarity: true,
    },
    ModelPreset {
        key: "qwen35-0.8b",
        name: "Qwen3.5-0.8B",
        label: "Qwen3.5-0.8B",
        tier: ModelTier::UltraLight,
        size_label: "774 MB",
        summary: "Qwen3.5-0.8B Q8_0, ~774 MB",
        tagline: "Tiny & fast for older/low-RAM CPUs (grammar only)",
        tooltip: "Qwen3.5-0.8B Q8_0 (~774 MB) — Ultra-lightweight proofreading for spelling & grammar on low-RAM CPUs",
        url: CPU_WEAK_MODEL_URL,
        is_uncensored: false,
        is_default: false,
        supports_wrong_words: false,
        supports_rewrite_clarity: false,
    },
];

pub fn preset_for_url(normalized_url: Option<&str>) -> Option<&'static ModelPreset> {
    let url = normalized_url?;
    MODEL_PRESETS.iter().find(|p| p.url == url)
}

pub fn preset_for_filename(file_name: &str) -> Option<&'static ModelPreset> {
    MODEL_PRESETS
        .iter()
        .find(|p| display_model_name(p.url).eq_ignore_ascii_case(file_name))
}

pub fn preset_by_key(key: &str) -> Option<&'static ModelPreset> {
    match key.trim().to_ascii_lowercase().as_str() {
        "qwen35-4b" | "qwen3.5-4b" | "gpu" => Some(&MODEL_PRESETS[0]),
        "gemma-4-e2b" | "gemma4" | "gemma-4" => Some(&MODEL_PRESETS[1]),
        "qwen35-2b" | "qwen3.5-2b" | "cpu-strong" | "cpu_strong" => Some(&MODEL_PRESETS[2]),
        "qwen35-0.8b" | "qwen3.5-0.8b" | "cpu-weak" | "cpu_weak" => Some(&MODEL_PRESETS[3]),
        _ => None,
    }
}

pub fn supports_wrong_word_fix(normalized_url: Option<&str>) -> bool {
    preset_for_url(normalized_url).map_or(true, |p| p.supports_wrong_words)
}

pub fn model_path_supports_wrong_word_fix(path: &Path) -> bool {
    path.file_name()
        .and_then(|s| s.to_str())
        .and_then(preset_for_filename)
        .map_or(true, |p| p.supports_wrong_words)
}

pub fn supports_rewrite_clarity(normalized_url: Option<&str>) -> bool {
    preset_for_url(normalized_url).map_or(true, |p| p.supports_rewrite_clarity)
}

pub fn model_path_supports_rewrite_clarity(path: &Path) -> bool {
    path.file_name()
        .and_then(|s| s.to_str())
        .and_then(preset_for_filename)
        .map_or(true, |p| p.supports_rewrite_clarity)
}

pub fn is_local_model_url(url: &str) -> bool {
    url.trim().starts_with(LOCAL_MODEL_URL_PREFIX)
}

pub fn local_file_url(file_name: &str) -> String {
    format!("{LOCAL_MODEL_URL_PREFIX}{}", file_name.trim())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotkeyBinding {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
    pub vk: u32,
}

impl Default for HotkeyBinding {
    fn default() -> Self {
        Self {
            ctrl: true,
            alt: false,
            shift: true,
            win: false,
            vk: 0x47, // Ctrl + Shift + G (avoids MacBook media key F8)
        }
    }
}

impl HotkeyBinding {
    pub fn is_valid(&self) -> bool {
        if vk_to_name(self.vk).is_none() {
            return false;
        }
        let is_function_key = (0x70..=0x7B).contains(&self.vk);
        is_function_key || self.ctrl || self.alt || self.shift || self.win
    }

    pub fn display_label(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.ctrl {
            parts.push("Ctrl".to_string());
        }
        if self.alt {
            parts.push("Option".to_string());
        }
        if self.shift {
            parts.push("Shift".to_string());
        }
        if self.win {
            parts.push("Cmd".to_string());
        }
        let key_name = vk_to_name(self.vk).unwrap_or_else(|| format!("0x{:02X}", self.vk));
        parts.push(key_name);
        parts.join(" + ")
    }
}

pub fn vk_to_name(vk: u32) -> Option<String> {
    match vk {
        0x41..=0x5A => Some(((vk as u8) as char).to_string()),
        0x30..=0x39 => Some(((vk as u8) as char).to_string()),
        0x70..=0x7B => Some(format!("F{}", vk - 0x70 + 1)),
        0x20 => Some("Space".to_string()),
        0x09 => Some("Tab".to_string()),
        0x2D => Some("Insert".to_string()),
        0x2E => Some("Delete".to_string()),
        0x24 => Some("Home".to_string()),
        0x23 => Some("End".to_string()),
        0x21 => Some("PageUp".to_string()),
        0x22 => Some("PageDown".to_string()),
        0x25 => Some("Left".to_string()),
        0x26 => Some("Up".to_string()),
        0x27 => Some("Right".to_string()),
        0x28 => Some("Down".to_string()),
        0xBD => Some("-".to_string()),
        0xBB => Some("=".to_string()),
        0xDB => Some("[".to_string()),
        0xDD => Some("]".to_string()),
        0xBA => Some(";".to_string()),
        0xDE => Some("'".to_string()),
        0xBC => Some(",".to_string()),
        0xBE => Some(".".to_string()),
        0xBF => Some("/".to_string()),
        0xC0 => Some("`".to_string()),
        0xDC => Some("\\".to_string()),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WindowState {
    pub x: i32,
    pub y: i32,
    pub width: f32,
    pub height: f32,
    #[serde(default)]
    pub maximized: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IgnoreWordEntry {
    pub word: String,
    #[serde(default)]
    pub match_case: bool,
    #[serde(default)]
    pub ignore_word_boundary: bool,
}

pub fn ignore_word_collides(a: &IgnoreWordEntry, b: &IgnoreWordEntry) -> bool {
    a.match_case == b.match_case
        && if a.match_case {
            a.word == b.word
        } else {
            a.word.to_lowercase() == b.word.to_lowercase()
        }
}

pub fn normalize_ignore_words(entries: Vec<IgnoreWordEntry>) -> Vec<IgnoreWordEntry> {
    let mut out: Vec<IgnoreWordEntry> = Vec::with_capacity(entries.len());
    for mut entry in entries {
        let trimmed = entry.word.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.len() != entry.word.len() {
            entry.word = trimmed.to_string();
        }
        if !out
            .iter()
            .any(|existing| ignore_word_collides(existing, &entry))
        {
            out.push(entry);
        }
    }
    out
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffPopupDismiss {
    #[default]
    Auto,
    Seconds(u32),
    Never,
}

pub const DIFF_POPUP_DISMISS_OPTIONS: &[DiffPopupDismiss] = &[
    DiffPopupDismiss::Auto,
    DiffPopupDismiss::Seconds(3),
    DiffPopupDismiss::Seconds(5),
    DiffPopupDismiss::Seconds(8),
    DiffPopupDismiss::Seconds(10),
    DiffPopupDismiss::Seconds(12),
    DiffPopupDismiss::Seconds(15),
    DiffPopupDismiss::Seconds(20),
    DiffPopupDismiss::Seconds(30),
    DiffPopupDismiss::Seconds(60),
    DiffPopupDismiss::Never,
];

impl DiffPopupDismiss {
    pub fn label(self) -> String {
        match self {
            Self::Auto => "Auto (4–8s)".to_string(),
            Self::Seconds(secs) => format!("{}s", secs.clamp(1, 300)),
            Self::Never => "Never".to_string(),
        }
    }

    pub fn resolve_duration_ms(self, adaptive_ms: u64) -> Option<u64> {
        match self {
            Self::Auto => Some(adaptive_ms),
            Self::Seconds(secs) => Some((secs.clamp(1, 300) as u64) * 1000),
            Self::Never => None,
        }
    }

    pub fn encode_u32(self) -> u32 {
        match self {
            Self::Auto => 0,
            Self::Seconds(secs) => secs.clamp(1, 300),
            Self::Never => u32::MAX,
        }
    }

    pub fn from_encoded_u32(raw: u32) -> Self {
        match raw {
            0 => Self::Auto,
            u32::MAX => Self::Never,
            secs => Self::Seconds(secs.clamp(1, 300)),
        }
    }
}

pub const IDLE_UNLOAD_OPTIONS: &[u32] = &[0, 5, 15, 30, 60];

pub fn format_idle_unload_label(minutes: u32) -> String {
    match minutes {
        0 => "Never".to_string(),
        1 => "1 min".to_string(),
        m => format!("{m} min"),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub model_url: String,
    pub model_dir: Option<String>,
    pub compute_mode: ComputeMode,
    pub hotkey: Option<HotkeyBinding>,
    pub fix_wrong_words: bool,
    pub toggle_power_hotkey: Option<HotkeyBinding>,
    pub rewrite_hotkey: Option<HotkeyBinding>,
    pub minimize_to_tray_on_close: bool,
    pub start_minimized: bool,
    pub launch_at_login: bool,
    pub auto_load_on_launch: bool,
    pub idle_unload_minutes: u32,
    pub show_notifications: bool,
    #[serde(default = "default_true")]
    pub show_diff_popup: bool,
    #[serde(default)]
    pub diff_popup_dismiss: DiffPopupDismiss,
    pub dark_mode: bool,
    pub window: Option<WindowState>,
    pub backup_dir: Option<String>,
    pub backup_keep_count: usize,
    pub ignore_words: Vec<IgnoreWordEntry>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            model_url: DEFAULT_MODEL_URL.to_string(),
            model_dir: None,
            compute_mode: ComputeMode::Auto,
            hotkey: Some(HotkeyBinding::default()),
            fix_wrong_words: false,
            toggle_power_hotkey: None,
            rewrite_hotkey: None,
            minimize_to_tray_on_close: false,
            start_minimized: false,
            launch_at_login: false,
            auto_load_on_launch: false,
            idle_unload_minutes: 0,
            show_notifications: true,
            show_diff_popup: true,
            diff_popup_dismiss: DiffPopupDismiss::Auto,
            dark_mode: true,
            window: None,
            backup_dir: None,
            backup_keep_count: DEFAULT_BACKUP_KEEP_COUNT,
            ignore_words: Vec::new(),
        }
    }
}

pub fn config_file_path() -> PathBuf {
    if let Some(dirs) = directories::ProjectDirs::from("", "", "LLM Grammarly") {
        dirs.config_dir().join("settings.json")
    } else if let Ok(home) = std::env::var("HOME") {
        PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join("LLM-Grammarly")
            .join("settings.json")
    } else {
        PathBuf::from("settings.json")
    }
}

fn legacy_config_file_path() -> PathBuf {
    if let Some(dirs) = directories::ProjectDirs::from("", "", "keyboard-llm") {
        dirs.config_dir().join("settings.json")
    } else if let Ok(home) = std::env::var("HOME") {
        PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join("keyboard-llm")
            .join("settings.json")
    } else {
        PathBuf::from("settings.json")
    }
}

/// Default model storage folder in macOS Application Support.
pub fn default_model_dir() -> PathBuf {
    if let Some(dirs) = directories::ProjectDirs::from("", "", "LLM Grammarly") {
        dirs.data_local_dir().join("Models")
    } else if let Ok(home) = std::env::var("HOME") {
        PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join("LLM-Grammarly")
            .join("Models")
    } else {
        PathBuf::from("Models")
    }
}

pub fn effective_model_dir(cfg: &AppConfig) -> PathBuf {
    if let Some(dir) = cfg.model_dir.as_deref() {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    default_model_dir()
}

pub fn default_backup_dir() -> PathBuf {
    fallback_backup_dir()
}

pub fn fallback_backup_dir() -> PathBuf {
    if let Some(dirs) = directories::ProjectDirs::from("", "", "LLM Grammarly") {
        dirs.data_local_dir().join("Backups")
    } else if let Ok(home) = std::env::var("HOME") {
        PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join("LLM-Grammarly")
            .join("Backups")
    } else {
        PathBuf::from("Backups")
    }
}

fn parse_config_str(raw: &str) -> AppConfig {
    let mut cfg: AppConfig = serde_json::from_str(raw).unwrap_or_default();
    if cfg.model_url.trim().is_empty() {
        cfg.model_url = DEFAULT_MODEL_URL.to_string();
    }
    if let Some(hk) = cfg.hotkey {
        if !hk.is_valid() {
            cfg.hotkey = Some(HotkeyBinding::default());
        }
    }
    if let Some(hk) = cfg.toggle_power_hotkey {
        if !hk.is_valid() || Some(hk) == cfg.hotkey {
            cfg.toggle_power_hotkey = None;
        }
    }
    if let Some(hk) = cfg.rewrite_hotkey {
        if !hk.is_valid() || Some(hk) == cfg.hotkey || Some(hk) == cfg.toggle_power_hotkey {
            cfg.rewrite_hotkey = None;
        }
    }
    if cfg.idle_unload_minutes > 240 {
        cfg.idle_unload_minutes = 240;
    }
    cfg.backup_keep_count = cfg.backup_keep_count.clamp(1, 500);
    cfg.ignore_words = normalize_ignore_words(cfg.ignore_words);
    cfg
}

pub fn load_config() -> AppConfig {
    let path = config_file_path();
    let raw = match fs::read_to_string(&path) {
        Ok(s) => s,
        Err(_) => {
            let legacy = legacy_config_file_path();
            let Ok(s) = fs::read_to_string(&legacy) else {
                return AppConfig::default();
            };
            s
        }
    };
    parse_config_str(&raw)
}

pub fn save_config_to_path(path: &Path, cfg: &AppConfig) -> Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create config dir {}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(cfg)?;
    let mut tmp_os = path.as_os_str().to_os_string();
    tmp_os.push(".tmp");
    let tmp_path = PathBuf::from(tmp_os);

    {
        let mut tmp_file = File::create(&tmp_path)
            .with_context(|| format!("Failed to create temp settings {}", tmp_path.display()))?;
        tmp_file
            .write_all(json.as_bytes())
            .and_then(|()| tmp_file.sync_all())
            .with_context(|| format!("Failed to write temp settings {}", tmp_path.display()))?;
    }

    if fs::rename(&tmp_path, path).is_err() {
        let _ = fs::remove_file(&tmp_path);
        fs::write(path, json.as_bytes())
            .with_context(|| format!("Failed to write settings to {}", path.display()))?;
    }
    Ok(())
}

pub fn save_config(cfg: &AppConfig) -> Result<()> {
    let path = config_file_path();
    save_config_to_path(&path, cfg)
}

/// Returns the `.part` staging path alongside `dest` without replacing the `.gguf` extension.
pub fn partial_download_path(dest: &Path) -> PathBuf {
    let mut os = dest.as_os_str().to_os_string();
    os.push(".part");
    PathBuf::from(os)
}

/// Validates and normalizes a model download URL.
/// Converts Hugging Face `/blob/` links automatically into `/resolve/` direct download links.
pub fn normalize_model_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("Model download link cannot be empty");
    }
    if let Some(local_name) = trimmed.strip_prefix(LOCAL_MODEL_URL_PREFIX) {
        let name = local_name.trim();
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains('/')
            || name.contains('\\')
            || name.contains('\0')
        {
            bail!("Local model reference must name a file in the storage folder");
        }
        return Ok(format!("{LOCAL_MODEL_URL_PREFIX}{name}"));
    }
    if !(trimmed.starts_with("https://") || trimmed.starts_with("http://")) {
        bail!("Model download link must start with https:// or http://");
    }

    let mut normalized = trimmed.to_string();
    if let Some(after_scheme) = normalized
        .strip_prefix("https://")
        .or_else(|| normalized.strip_prefix("http://"))
    {
        let host = after_scheme.split('/').next().unwrap_or("");
        if host.eq_ignore_ascii_case("huggingface.co")
            || host.to_ascii_lowercase().ends_with(".huggingface.co")
        {
            if let Some(idx) = normalized.find("/blob/") {
                normalized.replace_range(idx..idx + "/blob/".len(), "/resolve/");
            }
        }
    }

    Ok(normalized)
}

fn raw_url_filename(normalized_url: &str) -> String {
    let without_fragment = normalized_url.split('#').next().unwrap_or(normalized_url);
    let without_query = without_fragment.split('?').next().unwrap_or(without_fragment);
    let segment = without_query
        .rsplit('/')
        .find(|s| !s.is_empty())
        .unwrap_or("model.gguf");

    let sanitized: String = segment
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();

    if sanitized.is_empty() {
        "model.gguf".to_string()
    } else if sanitized.to_ascii_lowercase().ends_with(".gguf") {
        sanitized
    } else {
        format!("{sanitized}.gguf")
    }
}

/// Returns the local GGUF file path inside the active model storage folder.
pub fn local_model_path(storage_dir: &Path, normalized_url: &str) -> PathBuf {
    if let Some(local_name) = normalized_url.strip_prefix(LOCAL_MODEL_URL_PREFIX) {
        return storage_dir.join(local_name);
    }
    storage_dir.join(raw_url_filename(normalized_url))
}

/// Returns the human-friendly model filename.
pub fn display_model_name(normalized_url: &str) -> String {
    if let Some(local_name) = normalized_url.strip_prefix(LOCAL_MODEL_URL_PREFIX) {
        return local_name.to_string();
    }
    raw_url_filename(normalized_url)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedModelFile {
    pub path: PathBuf,
    pub file_name: String,
    pub size_bytes: u64,
    pub is_partial: bool,
}

/// Scans `dir` non-recursively for `.gguf` and `.gguf.part` model files, sorted by size desc then name asc.
pub fn list_cached_models(dir: &Path) -> Vec<CachedModelFile> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let path = entry.path();
        let Some(name_os) = path.file_name() else {
            continue;
        };
        let file_name = name_os.to_string_lossy().into_owned();
        let lower = file_name.to_ascii_lowercase();
        let is_partial = if lower.ends_with(".gguf.part") {
            true
        } else if lower.ends_with(".gguf") {
            false
        } else {
            continue;
        };
        let size_bytes = entry.metadata().map(|m| m.len()).unwrap_or(0);
        out.push(CachedModelFile {
            path,
            file_name,
            size_bytes,
            is_partial,
        });
    }
    out.sort_by(|a, b| {
        b.size_bytes
            .cmp(&a.size_bytes)
            .then_with(|| a.file_name.to_ascii_lowercase().cmp(&b.file_name.to_ascii_lowercase()))
    });
    out
}

/// Deletes a cached `.gguf` or `.gguf.part` file, also removing any `.meta` sidecar for partial downloads.
pub fn delete_cached_model_file(path: &Path) -> std::io::Result<()> {
    fs::remove_file(path)?;
    let is_partial = path
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|n| n.to_ascii_lowercase().ends_with(".gguf.part"));
    if is_partial {
        let mut meta = path.as_os_str().to_os_string();
        meta.push(".meta");
        let _ = fs::remove_file(PathBuf::from(meta));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_hf_blob_links_and_rejects_invalid() {
        let blob = "  https://huggingface.co/HauhauCS/Qwen3.5-4B-Uncensored-HauhauCS-Aggressive/blob/main/Qwen3.5-4B-Uncensored-HauhauCS-Aggressive-Q4_K_M.gguf?download=true  ";
        let norm = normalize_model_url(blob).unwrap();
        assert_eq!(
            norm,
            "https://huggingface.co/HauhauCS/Qwen3.5-4B-Uncensored-HauhauCS-Aggressive/resolve/main/Qwen3.5-4B-Uncensored-HauhauCS-Aggressive-Q4_K_M.gguf?download=true"
        );
        assert!(normalize_model_url("").is_err());
        assert!(normalize_model_url("ftp://example.com/a.gguf").is_err());
    }

    #[test]
    fn builds_local_model_path_inside_requested_storage_dir() {
        let u1 = "https://huggingface.co/a/repo/resolve/main/model.gguf";
        let d1 = Path::new("Models");
        assert_eq!(local_model_path(d1, u1), d1.join("model.gguf"));
        assert_eq!(display_model_name(u1), "model.gguf");

        let mut cfg = AppConfig::default();
        assert_eq!(effective_model_dir(&cfg), default_model_dir());
        cfg.model_dir = Some(" /tmp/LLMModels ".to_string());
        assert_eq!(effective_model_dir(&cfg), PathBuf::from("/tmp/LLMModels"));
    }

    #[test]
    fn hotkey_binding_validation_and_display() {
        let def = HotkeyBinding::default();
        assert!(def.is_valid());
        assert_eq!(def.display_label(), "Ctrl + Shift + G");

        let combo = HotkeyBinding {
            ctrl: true,
            alt: true,
            shift: false,
            win: true,
            vk: 0x47,
        };
        assert!(combo.is_valid());
        assert_eq!(combo.display_label(), "Ctrl + Option + Cmd + G");

        let bare_letter = HotkeyBinding {
            ctrl: false,
            alt: false,
            shift: false,
            win: false,
            vk: 0x41,
        };
        assert!(!bare_letter.is_valid());

        let bare_fn = HotkeyBinding {
            ctrl: false,
            alt: false,
            shift: false,
            win: false,
            vk: 0x70, // F1
        };
        assert!(bare_fn.is_valid());
        assert_eq!(bare_fn.display_label(), "F1");
    }

    #[test]
    fn window_state_roundtrip_and_backwards_compat() {
        let legacy_json = r#"{"model_url":"https://huggingface.co/a/b/resolve/main/m.gguf","minimize_to_tray_on_close":true}"#;
        let legacy_cfg: AppConfig = serde_json::from_str(legacy_json).unwrap();
        assert!(legacy_cfg.window.is_none());
        assert!(legacy_cfg.minimize_to_tray_on_close);

        let cfg = AppConfig {
            window: Some(WindowState {
                x: 1920,
                y: 120,
                width: 500.0,
                height: 510.0,
                maximized: false,
            }),
            ..Default::default()
        };
        let encoded = serde_json::to_string(&cfg).unwrap();
        let decoded: AppConfig = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.window, cfg.window);
    }

    #[test]
    fn dark_mode_defaults_true_and_roundtrips() {
        let def = AppConfig::default();
        assert!(def.dark_mode);

        let missing_field_json =
            r#"{"model_url":"https://huggingface.co/a/b/resolve/main/m.gguf"}"#;
        let decoded_missing: AppConfig = serde_json::from_str(missing_field_json).unwrap();
        assert!(decoded_missing.dark_mode);

        for mode in [false, true] {
            let cfg = AppConfig {
                dark_mode: mode,
                ..Default::default()
            };
            let encoded = serde_json::to_string(&cfg).unwrap();
            let decoded: AppConfig = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded.dark_mode, mode);
        }
    }

    #[test]
    fn aux_hotkeys_and_legacy_highlight_fields_compat() {
        let def = AppConfig::default();
        assert!(def.toggle_power_hotkey.is_none());

        let legacy_json = r#"{"model_url":"https://huggingface.co/a/b/resolve/main/m.gguf","fix_highlighted_only":true,"toggle_highlight_hotkey":{"ctrl":true,"alt":false,"shift":true,"win":false,"vk":72}}"#;
        let decoded_legacy: AppConfig = serde_json::from_str(legacy_json).unwrap();
        assert!(decoded_legacy.toggle_power_hotkey.is_none());

        let cfg = AppConfig {
            toggle_power_hotkey: Some(HotkeyBinding {
                ctrl: true,
                alt: true,
                shift: false,
                win: false,
                vk: 0x50, // Ctrl + Alt + P
            }),
            ..Default::default()
        };

        let encoded = serde_json::to_string(&cfg).unwrap();
        let decoded: AppConfig = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.toggle_power_hotkey, cfg.toggle_power_hotkey);
    }

    #[test]
    fn notifications_defaults_true_and_roundtrips() {
        let def = AppConfig::default();
        assert!(def.show_notifications);

        let legacy_json =
            r#"{"model_url":"https://huggingface.co/a/b/resolve/main/m.gguf"}"#;
        let decoded_legacy: AppConfig = serde_json::from_str(legacy_json).unwrap();
        assert!(decoded_legacy.show_notifications);

        for enabled in [false, true] {
            let cfg = AppConfig {
                show_notifications: enabled,
                ..Default::default()
            };
            let encoded = serde_json::to_string(&cfg).unwrap();
            let decoded: AppConfig = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded.show_notifications, enabled);
        }
    }

    #[test]
    fn model_presets_are_valid_and_distinct() {
        let mut filenames = std::collections::HashSet::new();
        for preset in MODEL_PRESETS {
            let norm = normalize_model_url(preset.url).unwrap();
            assert_eq!(norm, preset.url);
            assert!(filenames.insert(display_model_name(&norm)));
            assert_eq!(preset_for_url(Some(&norm)), Some(&preset));

            let blob_url = preset.url.replace("/resolve/main/", "/blob/main/");
            let norm_blob = normalize_model_url(&blob_url).unwrap();
            assert_eq!(preset_for_url(Some(&norm_blob)), Some(&preset));
        }
        assert_eq!(filenames.len(), MODEL_PRESETS.len());
        assert_eq!(
            preset_for_url(Some("https://huggingface.co/some/other/resolve/main/model.gguf")),
            None
        );
        assert_eq!(preset_for_url(None), None);
        assert_eq!(preset_by_key("qwen35-4b"), Some(&MODEL_PRESETS[0]));
        assert_eq!(preset_by_key("gpu"), Some(&MODEL_PRESETS[0]));
        assert_eq!(preset_by_key("gemma-4-e2b"), Some(&MODEL_PRESETS[1]));
        assert_eq!(preset_by_key("gemma4"), Some(&MODEL_PRESETS[1]));
        assert_eq!(preset_by_key("qwen35-2b"), Some(&MODEL_PRESETS[2]));
        assert_eq!(preset_by_key("CPU-STRONG"), Some(&MODEL_PRESETS[2]));
        assert_eq!(preset_by_key("qwen35-0.8b"), Some(&MODEL_PRESETS[3]));
        assert_eq!(preset_by_key("cpu_weak"), Some(&MODEL_PRESETS[3]));
        assert_eq!(preset_by_key("unknown"), None);

        assert_eq!(
            preset_for_filename("gemma-4-E2B-it-Q4_K_M.gguf"),
            Some(&MODEL_PRESETS[1])
        );
        assert_eq!(
            preset_for_filename("Qwen3.5-2B-Uncensored-HauhauCS-Aggressive-Q4_K_M.gguf"),
            Some(&MODEL_PRESETS[2])
        );
        assert_eq!(preset_for_filename("custom.gguf"), None);

        let local_norm = normalize_model_url("  local://custom-model.gguf  ").unwrap();
        assert_eq!(local_norm, "local://custom-model.gguf");
        assert!(is_local_model_url(&local_norm));
        assert_eq!(
            local_model_path(Path::new("/tmp/models"), &local_norm),
            PathBuf::from("/tmp/models/custom-model.gguf")
        );

        let spaced_local = normalize_model_url("  local://My Model (Q4).gguf  ").unwrap();
        assert_eq!(spaced_local, "local://My Model (Q4).gguf");
        assert_eq!(display_model_name(&spaced_local), "My Model (Q4).gguf");
        assert_eq!(
            local_model_path(Path::new("/tmp/models"), &spaced_local),
            PathBuf::from("/tmp/models/My Model (Q4).gguf")
        );

        assert!(normalize_model_url("local://").is_err());
        assert!(normalize_model_url("local://.").is_err());
        assert!(normalize_model_url("local://..").is_err());
        assert!(normalize_model_url("local://sub/a.gguf").is_err());
    }

    #[test]
    fn compute_mode_defaults_auto_and_roundtrips() {
        let def = AppConfig::default();
        assert_eq!(def.compute_mode, ComputeMode::Auto);

        let legacy_json =
            r#"{"model_url":"https://huggingface.co/a/b/resolve/main/m.gguf"}"#;
        let decoded_legacy: AppConfig = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(decoded_legacy.compute_mode, ComputeMode::Auto);

        for mode in [ComputeMode::Auto, ComputeMode::Cpu] {
            let cfg = AppConfig {
                compute_mode: mode,
                ..Default::default()
            };
            let encoded = serde_json::to_string(&cfg).unwrap();
            let decoded: AppConfig = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded.compute_mode, mode);
        }
    }

    #[test]
    fn partial_download_path_appends_part_without_replacing_extension() {
        let dest = Path::new("C:\\Models\\model.v1.gguf");
        assert_eq!(
            partial_download_path(dest),
            PathBuf::from("C:\\Models\\model.v1.gguf.part")
        );
        let no_ext = Path::new("C:\\Models\\weights");
        assert_eq!(
            partial_download_path(no_ext),
            PathBuf::from("C:\\Models\\weights.part")
        );
    }

    #[test]
    fn atomic_save_config_writes_cleanly_without_leaving_tmp() {
        let dir = std::env::temp_dir().join(format!("kbllm_cfg_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("settings.json");

        let cfg = AppConfig {
            compute_mode: ComputeMode::Cpu,
            ..Default::default()
        };
        save_config_to_path(&path, &cfg).unwrap();

        let raw = fs::read_to_string(&path).unwrap();
        let decoded: AppConfig = serde_json::from_str(&raw).unwrap();
        assert_eq!(decoded.compute_mode, ComputeMode::Cpu);
        assert!(!dir.join("settings.json.tmp").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_path_uses_llm_grammarly_folder() {
        let path = config_file_path();
        assert_eq!(
            path.file_name().and_then(|s| s.to_str()),
            Some("settings.json")
        );
        let suffix = Path::new("LLM-Grammarly").join("settings.json");
        assert!(
            path.ends_with(&suffix),
            "Expected config path to end with {:?}, got: {}",
            suffix,
            path.display()
        );
    }

    #[test]
    fn backup_config_defaults_and_roundtrips() {
        let def = AppConfig::default();
        assert!(def.backup_dir.is_none());
        assert_eq!(def.backup_keep_count, DEFAULT_BACKUP_KEEP_COUNT);

        let legacy_json =
            r#"{"model_url":"https://huggingface.co/a/b/resolve/main/m.gguf"}"#;
        let decoded_legacy: AppConfig = serde_json::from_str(legacy_json).unwrap();
        assert!(decoded_legacy.backup_dir.is_none());
        assert_eq!(decoded_legacy.backup_keep_count, DEFAULT_BACKUP_KEEP_COUNT);

        let cfg = AppConfig {
            backup_dir: Some("D:\\Backups".to_string()),
            backup_keep_count: 7,
            ..Default::default()
        };
        let encoded = serde_json::to_string(&cfg).unwrap();
        let decoded: AppConfig = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.backup_dir.as_deref(), Some("D:\\Backups"));
        assert_eq!(decoded.backup_keep_count, 7);
    }

    #[test]
    fn ignore_words_default_empty_roundtrip_and_normalize() {
        let def = AppConfig::default();
        assert!(def.ignore_words.is_empty());

        let legacy_json =
            r#"{"model_url":"https://huggingface.co/a/b/resolve/main/m.gguf"}"#;
        let decoded_legacy: AppConfig = serde_json::from_str(legacy_json).unwrap();
        assert!(decoded_legacy.ignore_words.is_empty());

        let cfg = AppConfig {
            ignore_words: vec![
                IgnoreWordEntry {
                    word: "shadowfox".to_string(),
                    match_case: false,
                    ignore_word_boundary: false,
                },
                IgnoreWordEntry {
                    word: "corpa".to_string(),
                    match_case: true,
                    ignore_word_boundary: true,
                },
            ],
            ..Default::default()
        };
        let encoded = serde_json::to_string(&cfg).unwrap();
        let decoded: AppConfig = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.ignore_words, cfg.ignore_words);

        let normalized = normalize_ignore_words(vec![
            IgnoreWordEntry {
                word: "   ".to_string(),
                match_case: false,
                ignore_word_boundary: false,
            },
            IgnoreWordEntry {
                word: "  shadowfox ".to_string(),
                match_case: false,
                ignore_word_boundary: false,
            },
            IgnoreWordEntry {
                word: "SHADOWFOX".to_string(),
                match_case: false,
                ignore_word_boundary: true,
            },
            IgnoreWordEntry {
                word: "US".to_string(),
                match_case: true,
                ignore_word_boundary: false,
            },
            IgnoreWordEntry {
                word: "us".to_string(),
                match_case: true,
                ignore_word_boundary: false,
            },
            IgnoreWordEntry {
                word: "US".to_string(),
                match_case: true,
                ignore_word_boundary: true,
            },
        ]);
        assert_eq!(
            normalized,
            vec![
                IgnoreWordEntry {
                    word: "shadowfox".to_string(),
                    match_case: false,
                    ignore_word_boundary: false,
                },
                IgnoreWordEntry {
                    word: "US".to_string(),
                    match_case: true,
                    ignore_word_boundary: false,
                },
                IgnoreWordEntry {
                    word: "us".to_string(),
                    match_case: true,
                    ignore_word_boundary: false,
                },
            ]
        );
    }

    #[test]
    fn fix_wrong_words_defaults_false_and_gates_cpu_weak() {
        let def = AppConfig::default();
        assert!(!def.fix_wrong_words);

        let legacy_json =
            r#"{"model_url":"https://huggingface.co/a/b/resolve/main/m.gguf"}"#;
        let decoded_legacy: AppConfig = serde_json::from_str(legacy_json).unwrap();
        assert!(!decoded_legacy.fix_wrong_words);

        let cfg = AppConfig {
            fix_wrong_words: true,
            ..Default::default()
        };
        let encoded = serde_json::to_string(&cfg).unwrap();
        let decoded: AppConfig = serde_json::from_str(&encoded).unwrap();
        assert!(decoded.fix_wrong_words);

        assert!(supports_wrong_word_fix(Some(DEFAULT_MODEL_URL)));
        assert!(supports_wrong_word_fix(Some(CPU_STRONG_MODEL_URL)));
        assert!(!supports_wrong_word_fix(Some(CPU_WEAK_MODEL_URL)));
        assert!(supports_wrong_word_fix(Some(
            "https://huggingface.co/custom/model/resolve/main/custom.gguf"
        )));
        assert!(supports_wrong_word_fix(None));

        assert!(model_path_supports_wrong_word_fix(Path::new(
            "/Models/Qwen3.5-4B-Uncensored-HauhauCS-Aggressive-Q4_K_M.gguf"
        )));
        assert!(model_path_supports_wrong_word_fix(Path::new(
            "/Models/Qwen3.5-2B-Uncensored-HauhauCS-Aggressive-Q4_K_M.gguf"
        )));
        assert!(!model_path_supports_wrong_word_fix(Path::new(
            "/Models/Qwen3.5-0.8B-Q8_0.gguf"
        )));
        assert!(model_path_supports_wrong_word_fix(Path::new(
            "/Models/custom.gguf"
        )));
    }

    #[test]
    fn rewrite_clarity_gates_cpu_weak() {
        assert!(supports_rewrite_clarity(Some(DEFAULT_MODEL_URL)));
        assert!(supports_rewrite_clarity(Some(CPU_STRONG_MODEL_URL)));
        assert!(!supports_rewrite_clarity(Some(CPU_WEAK_MODEL_URL)));
        assert!(supports_rewrite_clarity(Some(
            "https://huggingface.co/custom/model/resolve/main/custom.gguf"
        )));
        assert!(supports_rewrite_clarity(None));

        assert!(model_path_supports_rewrite_clarity(Path::new(
            "/Models/Qwen3.5-4B-Uncensored-HauhauCS-Aggressive-Q4_K_M.gguf"
        )));
        assert!(model_path_supports_rewrite_clarity(Path::new(
            "/Models/Qwen3.5-2B-Uncensored-HauhauCS-Aggressive-Q4_K_M.gguf"
        )));
        assert!(!model_path_supports_rewrite_clarity(Path::new(
            "/Models/Qwen3.5-0.8B-Q8_0.gguf"
        )));
        assert!(model_path_supports_rewrite_clarity(Path::new(
            "/Models/custom.gguf"
        )));
    }

    #[test]
    fn diff_popup_defaults_true_and_roundtrips() {
        let def = AppConfig::default();
        assert!(def.show_diff_popup);
        assert_eq!(def.diff_popup_dismiss, DiffPopupDismiss::Auto);

        let legacy_json =
            r#"{"model_url":"https://huggingface.co/a/b/resolve/main/m.gguf"}"#;
        let decoded_legacy: AppConfig = serde_json::from_str(legacy_json).unwrap();
        assert!(decoded_legacy.show_diff_popup);
        assert_eq!(decoded_legacy.diff_popup_dismiss, DiffPopupDismiss::Auto);

        for mode in [
            DiffPopupDismiss::Auto,
            DiffPopupDismiss::Seconds(15),
            DiffPopupDismiss::Never,
        ] {
            let cfg = AppConfig {
                show_diff_popup: false,
                diff_popup_dismiss: mode,
                ..Default::default()
            };
            let encoded = serde_json::to_string(&cfg).unwrap();
            let decoded: AppConfig = serde_json::from_str(&encoded).unwrap();
            assert!(!decoded.show_diff_popup);
            assert_eq!(decoded.diff_popup_dismiss, mode);
        }

        assert_eq!(
            DiffPopupDismiss::from_encoded_u32(DiffPopupDismiss::Auto.encode_u32()),
            DiffPopupDismiss::Auto
        );
        assert_eq!(
            DiffPopupDismiss::from_encoded_u32(DiffPopupDismiss::Seconds(10).encode_u32()),
            DiffPopupDismiss::Seconds(10)
        );
        assert_eq!(
            DiffPopupDismiss::from_encoded_u32(DiffPopupDismiss::Seconds(0).encode_u32()),
            DiffPopupDismiss::Seconds(1)
        );
        assert_eq!(
            DiffPopupDismiss::from_encoded_u32(DiffPopupDismiss::Seconds(999).encode_u32()),
            DiffPopupDismiss::Seconds(300)
        );
        assert_eq!(
            DiffPopupDismiss::from_encoded_u32(DiffPopupDismiss::Never.encode_u32()),
            DiffPopupDismiss::Never
        );

        assert_eq!(DiffPopupDismiss::Auto.resolve_duration_ms(4600), Some(4600));
        assert_eq!(
            DiffPopupDismiss::Seconds(15).resolve_duration_ms(4600),
            Some(15000)
        );
        assert_eq!(
            DiffPopupDismiss::Seconds(0).resolve_duration_ms(4600),
            Some(1000)
        );
        assert_eq!(DiffPopupDismiss::Never.resolve_duration_ms(4600), None);
    }

    #[test]
    fn list_cached_models_scans_gguf_and_part_files_non_recursively() {
        let dir = std::env::temp_dir().join(format!("kbllm_list_models_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("nested")).unwrap();

        fs::write(dir.join("small.gguf"), vec![0u8; 100]).unwrap();
        fs::write(dir.join("large.gguf"), vec![0u8; 500]).unwrap();
        fs::write(dir.join("partial.gguf.part"), vec![0u8; 250]).unwrap();
        fs::write(dir.join("notes.txt"), b"ignore me").unwrap();
        fs::write(dir.join("nested").join("inside.gguf"), vec![0u8; 999]).unwrap();

        let listed = list_cached_models(&dir);
        let summary: Vec<(&str, u64, bool)> = listed
            .iter()
            .map(|m| (m.file_name.as_str(), m.size_bytes, m.is_partial))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("large.gguf", 500, false),
                ("partial.gguf.part", 250, true),
                ("small.gguf", 100, false),
            ]
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn new_automation_and_rewrite_config_defaults_and_roundtrips() {
        let def = AppConfig::default();
        assert!(def.rewrite_hotkey.is_none());
        assert!(!def.start_minimized);
        assert!(!def.launch_at_login);
        assert!(!def.auto_load_on_launch);
        assert_eq!(def.idle_unload_minutes, 0);

        let cfg = AppConfig {
            rewrite_hotkey: Some(HotkeyBinding {
                ctrl: true,
                alt: false,
                shift: true,
                win: false,
                vk: 0x52,
            }),
            start_minimized: true,
            launch_at_login: true,
            auto_load_on_launch: true,
            idle_unload_minutes: 15,
            ..Default::default()
        };
        let encoded = serde_json::to_string(&cfg).unwrap();
        let decoded: AppConfig = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.rewrite_hotkey, cfg.rewrite_hotkey);
        assert!(decoded.start_minimized);
        assert!(decoded.launch_at_login);
        assert!(decoded.auto_load_on_launch);
        assert_eq!(decoded.idle_unload_minutes, 15);
        assert_eq!(format_idle_unload_label(0), "Never");
        assert_eq!(format_idle_unload_label(15), "15 min");
    }

    #[test]
    fn delete_cached_model_file_cleans_up_partial_meta_sidecar() {
        let dir = std::env::temp_dir().join(format!("kbllm_del_model_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let part = dir.join("model.gguf.part");
        let meta = dir.join("model.gguf.part.meta");
        let keep = dir.join("unrelated.txt");
        fs::write(&part, b"partial").unwrap();
        fs::write(&meta, b"etag").unwrap();
        fs::write(&keep, b"keep").unwrap();

        delete_cached_model_file(&part).unwrap();
        assert!(!part.exists());
        assert!(!meta.exists());
        assert!(keep.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fix_hotkey_unbind_roundtrips_and_preserves_legacy_compat() {
        let def = AppConfig::default();
        assert_eq!(def.hotkey, Some(HotkeyBinding::default()));

        // Missing hotkey field falls back to default binding.
        let missing = parse_config_str("{}");
        assert_eq!(missing.hotkey, Some(HotkeyBinding::default()));

        // Legacy object format deserializes as Some(binding).
        let legacy = parse_config_str(
            r#"{"hotkey":{"ctrl":true,"alt":false,"shift":true,"win":false,"vk":71}}"#,
        );
        assert_eq!(
            legacy.hotkey,
            Some(HotkeyBinding {
                ctrl: true,
                alt: false,
                shift: true,
                win: false,
                vk: 0x47,
            })
        );

        // Explicit null roundtrips as unbound (None) and lets aux hotkeys claim the default key.
        let mut unbound_cfg = AppConfig::default();
        unbound_cfg.hotkey = None;
        unbound_cfg.rewrite_hotkey = Some(HotkeyBinding::default());
        let encoded = serde_json::to_string(&unbound_cfg).unwrap();
        let parsed = parse_config_str(&encoded);
        assert_eq!(parsed.hotkey, None);
        assert_eq!(parsed.rewrite_hotkey, Some(HotkeyBinding::default()));

        // Invalid Fix hotkey falls back to default (and clears colliding aux hotkeys).
        let invalid_json = format!(
            r#"{{"hotkey":{{"ctrl":false,"alt":false,"shift":false,"win":false,"vk":65}},"toggle_power_hotkey":{}}}"#,
            serde_json::to_string(&HotkeyBinding::default()).unwrap()
        );
        let sanitized = parse_config_str(&invalid_json);
        assert_eq!(sanitized.hotkey, Some(HotkeyBinding::default()));
        assert_eq!(sanitized.toggle_power_hotkey, None);
    }
}
