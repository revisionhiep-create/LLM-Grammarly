use eframe::egui;
use std::path::Path;
use std::sync::{Arc, OnceLock};

fn family_semibold() -> egui::FontFamily {
    static FAM: OnceLock<egui::FontFamily> = OnceLock::new();
    FAM.get_or_init(|| egui::FontFamily::Name(Arc::from("semibold")))
        .clone()
}

fn family_bold() -> egui::FontFamily {
    static FAM: OnceLock<egui::FontFamily> = OnceLock::new();
    FAM.get_or_init(|| egui::FontFamily::Name(Arc::from("bold")))
        .clone()
}

pub fn font_regular(size: f32) -> egui::FontId {
    egui::FontId::new(size, egui::FontFamily::Proportional)
}

pub fn font_semibold(size: f32) -> egui::FontId {
    egui::FontId::new(size, family_semibold())
}

pub fn font_bold(size: f32) -> egui::FontId {
    egui::FontId::new(size, family_bold())
}

pub fn text_regular(text: impl Into<String>, size: f32, color: egui::Color32) -> egui::RichText {
    egui::RichText::new(text).font(font_regular(size)).color(color)
}

pub fn text_semibold(text: impl Into<String>, size: f32, color: egui::Color32) -> egui::RichText {
    egui::RichText::new(text).font(font_semibold(size)).color(color)
}

pub fn text_bold(text: impl Into<String>, size: f32, color: egui::Color32) -> egui::RichText {
    egui::RichText::new(text).font(font_bold(size)).color(color)
}

pub fn heading_with_subtitle(
    title: &str,
    subtitle: &str,
    title_size: f32,
    subtitle_size: f32,
    theme: &ThemeColors,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    job.append(
        title,
        0.0,
        egui::TextFormat {
            font_id: font_bold(title_size),
            color: theme.text_primary,
            ..Default::default()
        },
    );
    if !subtitle.is_empty() {
        job.append(
            " ",
            0.0,
            egui::TextFormat {
                font_id: font_regular(subtitle_size),
                color: theme.text_muted,
                ..Default::default()
            },
        );
        job.append(
            subtitle,
            0.0,
            egui::TextFormat {
                font_id: font_regular(subtitle_size),
                color: theme.text_muted,
                ..Default::default()
            },
        );
    }
    job
}

fn read_be_u16(bytes: &[u8], off: usize) -> Option<u16> {
    let slice: [u8; 2] = bytes.get(off..off.checked_add(2)?)?.try_into().ok()?;
    Some(u16::from_be_bytes(slice))
}

fn read_be_u32(bytes: &[u8], off: usize) -> Option<u32> {
    let slice: [u8; 4] = bytes.get(off..off.checked_add(4)?)?.try_into().ok()?;
    Some(u32::from_be_bytes(slice))
}

fn is_valid_sfnt_magic(magic: Option<&[u8]>) -> bool {
    matches!(magic, Some([0x00, 0x01, 0x00, 0x00] | b"OTTO" | b"true"))
}

fn find_ttc_face_index(bytes: &[u8], target_weights: &[u16]) -> Option<u32> {
    if bytes.get(0..4) != Some(b"ttcf") {
        return None;
    }
    let num_fonts = read_be_u32(bytes, 8)? as usize;
    let max_fonts = num_fonts.min(128);
    if 12usize.checked_add(max_fonts.checked_mul(4)?)? > bytes.len() {
        return None;
    }

    for &wanted_weight in target_weights {
        for i in 0..max_fonts {
            let Some(face_off) = read_be_u32(bytes, 12 + i * 4).map(|v| v as usize) else {
                continue;
            };
            if !is_valid_sfnt_magic(bytes.get(face_off..face_off.saturating_add(4))) {
                continue;
            }
            let Some(num_tables) = read_be_u16(bytes, face_off + 4).map(|v| v as usize) else {
                continue;
            };
            let table_dir_start = match face_off.checked_add(12) {
                Some(v) => v,
                None => continue,
            };
            let max_tables = num_tables.min(256);
            for t in 0..max_tables {
                let rec = match table_dir_start.checked_add(t * 16) {
                    Some(v) => v,
                    None => break,
                };
                if bytes.get(rec..rec + 4) != Some(b"OS/2") {
                    continue;
                }
                let (Some(os2_off), Some(os2_len)) = (
                    read_be_u32(bytes, rec + 8).map(|v| v as usize),
                    read_be_u32(bytes, rec + 12).map(|v| v as usize),
                ) else {
                    break;
                };
                if os2_len < 64 || os2_off.checked_add(64).map_or(true, |end| end > bytes.len()) {
                    break;
                }
                let (Some(weight), Some(width), Some(fs_sel)) = (
                    read_be_u16(bytes, os2_off + 4),
                    read_be_u16(bytes, os2_off + 6),
                    read_be_u16(bytes, os2_off + 62),
                ) else {
                    break;
                };
                // Upright (bit 0 == 0), normal width (usWidthClass == 5)
                if width == 5 && (fs_sel & 1) == 0 && weight == wanted_weight {
                    return Some(i as u32);
                }
                break;
            }
        }
    }
    None
}

fn load_sfnt_font(path: &Path, tweak: egui::FontTweak) -> Option<Arc<egui::FontData>> {
    let bytes = std::fs::read(path).ok()?;
    if bytes.len() < 12 || !is_valid_sfnt_magic(bytes.get(0..4)) {
        return None;
    }
    Some(Arc::new(egui::FontData::from_owned(bytes).tweak(tweak)))
}

fn load_first_sfnt(paths: &[&str], tweak: egui::FontTweak) -> Option<Arc<egui::FontData>> {
    paths
        .iter()
        .find_map(|p| load_sfnt_font(Path::new(p), tweak))
}

pub fn install_fonts(ctx: &egui::Context) {
    const MAC_TWEAK: egui::FontTweak = egui::FontTweak {
        scale: 1.04,
        y_offset_factor: 0.0,
        y_offset: 0.0,
        baseline_offset_factor: 0.0,
    };

    let mut fonts = egui::FontDefinitions::default();
    let default_fallbacks = fonts
        .families
        .get(&egui::FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();

    let ttc_bytes = std::fs::read("/System/Library/Fonts/HelveticaNeue.ttc").ok();

    let mut load_weight = |name: &str, weights: &[u16], fallbacks: &[&str]| -> Option<String> {
        let data = ttc_bytes
            .as_deref()
            .and_then(|bytes| {
                let idx = find_ttc_face_index(bytes, weights)?;
                let mut fd = egui::FontData::from_owned(bytes.to_vec()).tweak(MAC_TWEAK);
                fd.index = idx;
                Some(Arc::new(fd))
            })
            .or_else(|| load_first_sfnt(fallbacks, MAC_TWEAK))?;
        fonts.font_data.insert(name.to_string(), data);
        Some(name.to_string())
    };

    let reg_id = load_weight(
        "ui_regular",
        &[400],
        &[
            "/System/Library/Fonts/Supplemental/Arial.ttf",
            "/System/Library/Fonts/SFNS.ttf",
        ],
    );
    let sb_id = load_weight(
        "ui_semibold",
        &[600, 500],
        &["/System/Library/Fonts/Supplemental/Arial Bold.ttf"],
    );
    let bold_id = load_weight(
        "ui_bold",
        &[700],
        &["/System/Library/Fonts/Supplemental/Arial Bold.ttf"],
    );

    let mut prop_list = Vec::new();
    if let Some(id) = &reg_id {
        prop_list.push(id.clone());
    }
    prop_list.extend(default_fallbacks.iter().cloned());
    fonts.families.insert(egui::FontFamily::Proportional, prop_list);

    let mut sb_list = Vec::new();
    if let Some(id) = &sb_id {
        sb_list.push(id.clone());
    }
    if let Some(id) = &reg_id {
        sb_list.push(id.clone());
    }
    sb_list.extend(default_fallbacks.iter().cloned());
    fonts.families.insert(family_semibold(), sb_list);

    let mut bold_list = Vec::new();
    if let Some(id) = &bold_id {
        bold_list.push(id.clone());
    }
    if let Some(id) = &sb_id {
        bold_list.push(id.clone());
    }
    if let Some(id) = &reg_id {
        bold_list.push(id.clone());
    }
    bold_list.extend(default_fallbacks);
    fonts.families.insert(family_bold(), bold_list);

    ctx.set_fonts(fonts);
    ctx.style_mut(|style| {
        style.text_styles.insert(egui::TextStyle::Heading, font_bold(18.0));
        style.text_styles.insert(egui::TextStyle::Body, font_regular(12.5));
        style.text_styles.insert(egui::TextStyle::Button, font_semibold(12.0));
        style.text_styles.insert(egui::TextStyle::Small, font_regular(11.5));
        style
            .text_styles
            .insert(egui::TextStyle::Monospace, egui::FontId::monospace(12.0));
    });
}

#[derive(Clone, Copy)]
pub struct ThemeColors {
    pub bg_window: egui::Color32,
    pub bg_card: egui::Color32,
    pub bg_input: egui::Color32,
    pub bg_callout: egui::Color32,
    pub bg_callout_hover: egui::Color32,
    pub bg_callout_active: egui::Color32,
    pub bg_keycap: egui::Color32,
    pub keycap_bevel: egui::Color32,
    pub bg_track: egui::Color32,
    pub border_subtle: egui::Color32,
    pub border_med: egui::Color32,
    pub text_primary: egui::Color32,
    pub text_muted: egui::Color32,
    pub text_subtle: egui::Color32,
    pub accent_fill: egui::Color32,
    pub accent_hover: egui::Color32,
    pub accent_soft: egui::Color32,
    pub accent_border: egui::Color32,
    pub accent_text: egui::Color32,
    pub btn_sec_bg: egui::Color32,
    pub btn_sec_hover: egui::Color32,
    pub dot_ready: egui::Color32,
    pub dot_busy: egui::Color32,
    pub dot_off: egui::Color32,
    pub error_bg: egui::Color32,
    pub error_border: egui::Color32,
    pub error_text: egui::Color32,
    pub diff_ins_bg: egui::Color32,
    pub selection_bg: egui::Color32,
    pub power_border_off: egui::Color32,
}

impl ThemeColors {
    pub const fn light() -> Self {
        Self {
            bg_window: egui::Color32::from_rgb(245, 244, 237),         // #F5F4ED
            bg_card: egui::Color32::from_rgb(250, 249, 245),           // #FAF9F5
            bg_input: egui::Color32::from_rgb(255, 255, 255),          // #FFFFFF
            bg_callout: egui::Color32::from_rgb(240, 238, 230),        // #F0EEE6
            bg_callout_hover: egui::Color32::from_rgb(232, 230, 220),  // #E8E6DC
            bg_callout_active: egui::Color32::from_rgb(223, 221, 210), // #DFDDD2
            bg_keycap: egui::Color32::from_rgb(255, 255, 255),         // #FFFFFF
            keycap_bevel: egui::Color32::from_rgb(214, 211, 200),      // #D6D3C8
            bg_track: egui::Color32::from_rgb(229, 226, 217),          // #E5E2D9
            border_subtle: egui::Color32::from_rgb(232, 230, 220),     // #E8E6DC
            border_med: egui::Color32::from_rgb(209, 207, 197),        // #D1CFC5
            text_primary: egui::Color32::from_rgb(20, 20, 19),         // #141413
            text_muted: egui::Color32::from_rgb(94, 93, 89),           // #5E5D59
            text_subtle: egui::Color32::from_rgb(135, 134, 127),       // #87867F
            accent_fill: egui::Color32::from_rgb(184, 87, 56),         // #B85738
            accent_hover: egui::Color32::from_rgb(163, 75, 47),        // #A34B2F
            accent_soft: egui::Color32::from_rgb(246, 233, 227),       // #F6E9E3
            accent_border: egui::Color32::from_rgb(216, 153, 130),     // #D89982
            accent_text: egui::Color32::from_rgb(255, 255, 255),       // #FFFFFF
            btn_sec_bg: egui::Color32::from_rgb(237, 235, 226),        // #EDEBE2
            btn_sec_hover: egui::Color32::from_rgb(227, 224, 213),     // #E3E0D5
            dot_ready: egui::Color32::from_rgb(63, 133, 88),           // #3F8558
            dot_busy: egui::Color32::from_rgb(194, 136, 42),           // #C2882A
            dot_off: egui::Color32::from_rgb(154, 152, 144),           // #9A9890
            error_bg: egui::Color32::from_rgb(253, 242, 241),          // #FDF2F1
            error_border: egui::Color32::from_rgb(229, 184, 179),      // #E5B8B3
            error_text: egui::Color32::from_rgb(181, 51, 51),          // #B53333
            diff_ins_bg: egui::Color32::from_rgb(230, 243, 234),       // #E6F3EA
            selection_bg: egui::Color32::from_rgb(238, 216, 206),      // #EED8CE
            power_border_off: egui::Color32::from_rgb(200, 197, 188),  // #C8C5BC
        }
    }

    pub const fn dark() -> Self {
        Self {
            bg_window: egui::Color32::from_rgb(20, 20, 19),            // #141413
            bg_card: egui::Color32::from_rgb(31, 30, 28),              // #1F1E1C
            bg_input: egui::Color32::from_rgb(23, 22, 21),             // #171615
            bg_callout: egui::Color32::from_rgb(38, 37, 34),           // #262522
            bg_callout_hover: egui::Color32::from_rgb(48, 46, 43),     // #302E2B
            bg_callout_active: egui::Color32::from_rgb(58, 56, 52),    // #3A3834
            bg_keycap: egui::Color32::from_rgb(44, 42, 39),            // #2C2A27
            keycap_bevel: egui::Color32::from_rgb(14, 14, 13),         // #0E0E0D
            bg_track: egui::Color32::from_rgb(51, 49, 46),             // #33312E
            border_subtle: egui::Color32::from_rgb(46, 45, 42),        // #2E2D2A
            border_med: egui::Color32::from_rgb(66, 64, 60),           // #42403C
            text_primary: egui::Color32::from_rgb(242, 240, 234),      // #F2F0EA
            text_muted: egui::Color32::from_rgb(176, 174, 165),        // #B0AEA5
            text_subtle: egui::Color32::from_rgb(126, 124, 117),       // #7E7C75
            accent_fill: egui::Color32::from_rgb(217, 119, 87),        // #D97757
            accent_hover: egui::Color32::from_rgb(226, 137, 107),      // #E2896B
            accent_soft: egui::Color32::from_rgb(58, 37, 30),          // #3A251E
            accent_border: egui::Color32::from_rgb(143, 77, 55),       // #8F4D37
            accent_text: egui::Color32::from_rgb(20, 20, 19),          // #141413
            btn_sec_bg: egui::Color32::from_rgb(43, 42, 39),           // #2B2A27
            btn_sec_hover: egui::Color32::from_rgb(54, 52, 48),        // #363430
            dot_ready: egui::Color32::from_rgb(92, 166, 116),          // #5CA674
            dot_busy: egui::Color32::from_rgb(217, 164, 74),           // #D9A44A
            dot_off: egui::Color32::from_rgb(126, 124, 117),           // #7E7C75
            error_bg: egui::Color32::from_rgb(52, 31, 30),             // #341F1E
            error_border: egui::Color32::from_rgb(117, 60, 55),        // #753C37
            error_text: egui::Color32::from_rgb(240, 138, 130),        // #F08A82
            diff_ins_bg: egui::Color32::from_rgb(32, 49, 38),          // #203126
            selection_bg: egui::Color32::from_rgb(89, 53, 40),         // #593528
            power_border_off: egui::Color32::from_rgb(102, 99, 93),    // #66635D
        }
    }

    pub fn for_mode(dark_mode: bool) -> Self {
        if dark_mode {
            Self::dark()
        } else {
            Self::light()
        }
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    if (bytes as f64) >= GB * 0.95 {
        format!("{:.2} GB", (bytes as f64) / GB)
    } else {
        format!("{:.1} MB", (bytes as f64) / MB)
    }
}

pub fn format_speed(bps: f64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    if bps <= 1.0 {
        "— MB/s".to_string()
    } else {
        format!("{:.1} MB/s", bps / MB)
    }
}

pub fn format_eta(downloaded: u64, total: Option<u64>, speed_bps: f64) -> Option<String> {
    let total = total?;
    if total <= downloaded || speed_bps <= 1024.0 {
        return None;
    }
    let secs = ((total - downloaded) as f64 / speed_bps).ceil() as u64;
    if secs < 60 {
        Some(format!("~{secs}s left"))
    } else {
        let mins = secs / 60;
        let rem = secs % 60;
        Some(format!("~{mins}m {rem:02}s left"))
    }
}

pub fn shorten_middle(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars || max_chars < 12 {
        return text.to_string();
    }
    let keep = (max_chars - 3) / 2;
    let start: String = text.chars().take(keep).collect();
    let end: String = text.chars().skip(count - keep).collect();
    format!("{start}...{end}")
}

pub fn draw_neutral_progress_bar(
    ui: &mut egui::Ui,
    theme: &ThemeColors,
    frac: f32,
    indeterminate: bool,
) {
    let width = ui.available_width();
    let height = 10.0;
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    let radius = egui::CornerRadius::same(5);
    ui.painter().rect_filled(rect, radius, theme.bg_track);

    if indeterminate {
        ui.ctx().request_repaint();
        let t = ui.input(|i| i.time) as f32;
        let seg_w = (width * 0.28).max(36.0);
        let travel = (width - seg_w).max(1.0);
        let pos = ((t * 0.9).sin() * 0.5 + 0.5) * travel;
        let fill_rect = egui::Rect::from_min_size(
            egui::pos2(rect.min.x + pos, rect.min.y),
            egui::vec2(seg_w, height),
        );
        ui.painter()
            .rect_filled(fill_rect, radius, theme.accent_fill);
    } else if frac > 0.001 {
        let fill_w = (width * frac.clamp(0.0, 1.0)).max(height);
        let fill_rect =
            egui::Rect::from_min_size(rect.min, egui::vec2(fill_w.min(width), height));
        ui.painter()
            .rect_filled(fill_rect, radius, theme.accent_fill);
    }
}

pub fn card_frame(theme: &ThemeColors) -> egui::Frame {
    egui::Frame::new()
        .fill(theme.bg_card)
        .stroke(egui::Stroke::new(1.0_f32, theme.border_subtle))
        .corner_radius(egui::CornerRadius::same(11))
        .inner_margin(egui::Margin::same(14))
}

pub fn hairline_divider(ui: &mut egui::Ui, theme: &ThemeColors) {
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(egui::vec2(w, 8.0), egui::Sense::hover());
    let y = rect.center().y;
    ui.painter().line_segment(
        [egui::pos2(rect.left(), y), egui::pos2(rect.right(), y)],
        egui::Stroke::new(1.0_f32, theme.border_subtle),
    );
}

pub fn section_overline(ui: &mut egui::Ui, theme: &ThemeColors, label: &str) {
    ui.label(text_semibold(label.to_ascii_uppercase(), 10.5, theme.text_subtle));
}

pub fn segmented_tabs(
    ui: &mut egui::Ui,
    theme: &ThemeColors,
    id: egui::Id,
    labels: &[&str],
    selected: usize,
) -> Option<usize> {
    if labels.is_empty() {
        return None;
    }
    let count = labels.len();
    let selected = selected.min(count - 1);
    let total_w = ui.available_width();
    let height = 34.0;
    let pad = 3.0;
    let (track_rect, _) = ui.allocate_exact_size(egui::vec2(total_w, height), egui::Sense::hover());

    let painter = ui.painter();
    painter.rect_filled(track_rect, egui::CornerRadius::same(9), theme.bg_callout);
    painter.rect_stroke(
        track_rect,
        egui::CornerRadius::same(9),
        egui::Stroke::new(1.0_f32, theme.border_subtle),
        egui::StrokeKind::Inside,
    );

    let inner_rect = track_rect.shrink(pad);
    let seg_w = (inner_rect.width() / count as f32).max(40.0);
    let anim_idx = ui
        .ctx()
        .animate_value_with_time(id, selected as f32, 0.16)
        .clamp(0.0, (count - 1) as f32);

    let pill_rect = egui::Rect::from_min_size(
        egui::pos2(inner_rect.left() + anim_idx * seg_w, inner_rect.top()),
        egui::vec2(seg_w, inner_rect.height()),
    );
    painter.rect_filled(
        pill_rect.translate(egui::vec2(0.0, 1.0)),
        egui::CornerRadius::same(7),
        egui::Color32::from_rgba_unmultiplied(0, 0, 0, 18),
    );
    painter.rect_filled(pill_rect, egui::CornerRadius::same(7), theme.bg_card);
    painter.rect_stroke(
        pill_rect,
        egui::CornerRadius::same(7),
        egui::Stroke::new(1.0_f32, theme.border_med),
        egui::StrokeKind::Inside,
    );

    let mut clicked = None;
    for (idx, label) in labels.iter().enumerate() {
        let seg_rect = egui::Rect::from_min_size(
            egui::pos2(inner_rect.left() + idx as f32 * seg_w, inner_rect.top()),
            egui::vec2(seg_w, inner_rect.height()),
        );
        let resp = ui
            .interact(seg_rect, id.with(idx), egui::Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        let is_active = idx == selected;
        if !is_active && resp.hovered() {
            ui.painter().rect_filled(
                seg_rect.shrink(1.0),
                egui::CornerRadius::same(6),
                theme.bg_callout_hover,
            );
        }
        let text_col = if is_active {
            theme.text_primary
        } else if resp.hovered() {
            theme.text_primary
        } else {
            theme.text_muted
        };
        let rt = if is_active {
            text_bold(*label, 12.5, text_col)
        } else {
            text_semibold(*label, 12.5, text_col)
        };
        let galley = egui::WidgetText::from(rt).into_galley(
            ui,
            Some(egui::TextWrapMode::Truncate),
            (seg_w - 10.0).max(20.0),
            egui::TextStyle::Button,
        );
        let pos = egui::pos2(
            seg_rect.center().x - galley.size().x * 0.5,
            seg_rect.center().y - galley.size().y * 0.5,
        );
        ui.painter().galley(pos, galley, text_col);
        if resp.clicked() {
            clicked = Some(idx);
        }
    }
    clicked
}

#[allow(clippy::too_many_arguments)]
pub fn status_pill(
    ui: &mut egui::Ui,
    theme: &ThemeColors,
    dot_color: egui::Color32,
    label: &str,
    pulsing: bool,
    ready_glow: bool,
    clickable: bool,
    tooltip: &str,
) -> egui::Response {
    let halo_alpha = if pulsing {
        ui.ctx().request_repaint();
        let t = ui.input(|i| i.time) as f32;
        ((t * 3.8).sin() * 0.5 + 0.5) * 65.0 + 25.0
    } else if ready_glow {
        48.0
    } else {
        0.0
    };

    let galley = egui::WidgetText::from(text_semibold(label, 12.0, theme.text_primary)).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        200.0,
        egui::TextStyle::Button,
    );
    let pad_x = 10.0;
    let dot_w = 10.0;
    let gap = 6.0;
    let width = pad_x * 2.0 + dot_w + gap + galley.size().x;
    let height = 26.0;
    let sense = if clickable {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, mut response) = ui.allocate_exact_size(egui::vec2(width, height), sense);
    if clickable {
        response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    }

    let fill = if clickable && response.is_pointer_button_down_on() {
        theme.bg_callout_active
    } else if clickable && response.hovered() {
        theme.btn_sec_bg
    } else {
        theme.bg_card
    };
    let border = if clickable && response.hovered() {
        if ready_glow {
            theme.text_muted
        } else {
            theme.accent_border
        }
    } else if clickable {
        theme.border_med
    } else {
        theme.border_subtle
    };

    let radius = egui::CornerRadius::same(13);
    let painter = ui.painter();
    painter.rect_filled(rect, radius, fill);
    painter.rect_stroke(
        rect,
        radius,
        egui::Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );

    let dot_center = egui::pos2(rect.left() + pad_x + dot_w * 0.5, rect.center().y);
    if halo_alpha > 1.0 {
        let halo = egui::Color32::from_rgba_unmultiplied(
            dot_color.r(),
            dot_color.g(),
            dot_color.b(),
            halo_alpha as u8,
        );
        painter.circle_filled(dot_center, 5.8, halo);
    }
    painter.circle_filled(dot_center, 3.8, dot_color);

    let text_pos = egui::pos2(
        rect.left() + pad_x + dot_w + gap,
        rect.center().y - galley.size().y * 0.5,
    );
    painter.galley(text_pos, galley, theme.text_primary);

    if tooltip.is_empty() {
        response
    } else {
        response.on_hover_text(tooltip)
    }
}

pub fn settings_gear_button(
    ui: &mut egui::Ui,
    is_open: bool,
    theme: &ThemeColors,
) -> egui::Response {
    let (rect, mut response) =
        ui.allocate_exact_size(egui::vec2(28.0, 26.0), egui::Sense::click());
    response = response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text("Settings (Hotkeys, Options, Models, Ignore Words)");

    let fill = if is_open {
        theme.accent_soft
    } else if response.is_pointer_button_down_on() {
        theme.bg_callout_active
    } else if response.hovered() {
        theme.btn_sec_bg
    } else {
        theme.bg_card
    };
    let border = if is_open {
        theme.accent_border
    } else if response.hovered() {
        theme.border_med
    } else {
        theme.border_subtle
    };

    let radius = egui::CornerRadius::same(13);
    let painter = ui.painter();
    painter.rect_filled(rect, radius, fill);
    painter.rect_stroke(
        rect,
        radius,
        egui::Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );

    let icon_col = if is_open {
        theme.accent_fill
    } else if response.hovered() {
        theme.text_primary
    } else {
        theme.text_muted
    };
    let c = rect.center();
    painter.circle_stroke(c, 4.3, egui::Stroke::new(1.7_f32, icon_col));
    painter.circle_stroke(c, 1.8, egui::Stroke::new(1.2_f32, icon_col));
    let tooth_stroke = egui::Stroke::new(1.7_f32, icon_col);
    for i in 0..8 {
        let angle = (i as f32) * std::f32::consts::FRAC_PI_4;
        let (s, cs) = angle.sin_cos();
        let p0 = egui::pos2(c.x + cs * 4.5, c.y + s * 4.5);
        let p1 = egui::pos2(c.x + cs * 6.8, c.y + s * 6.8);
        painter.line_segment([p0, p1], tooth_stroke);
    }

    response
}

fn lerp_color(a: egui::Color32, b: egui::Color32, t: f32) -> egui::Color32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| -> u8 {
        ((x as f32) + ((y as f32) - (x as f32)) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    egui::Color32::from_rgb(mix(a.r(), b.r()), mix(a.g(), b.g()), mix(a.b(), b.b()))
}

fn draw_sun_icon(painter: &egui::Painter, center: egui::Pos2, radius: f32, color: egui::Color32) {
    painter.circle_filled(center, radius * 0.43, color);
    let inner_r = radius * 0.67;
    let outer_r = radius;
    let stroke = egui::Stroke::new(1.3_f32, color);
    for i in 0..8 {
        let angle = (i as f32) * std::f32::consts::FRAC_PI_4;
        let (s, c) = angle.sin_cos();
        let p0 = egui::pos2(center.x + c * inner_r, center.y + s * inner_r);
        let p1 = egui::pos2(center.x + c * outer_r, center.y + s * outer_r);
        painter.line_segment([p0, p1], stroke);
    }
}

fn draw_moon_icon(
    painter: &egui::Painter,
    center: egui::Pos2,
    radius: f32,
    color: egui::Color32,
    cutout_bg: egui::Color32,
) {
    painter.circle_filled(center, radius * 0.88, color);
    let cutout_center = egui::pos2(center.x + radius * 0.34, center.y - radius * 0.22);
    painter.circle_filled(cutout_center, radius * 0.78, cutout_bg);
}

pub fn theme_switch(ui: &mut egui::Ui, is_dark: bool, theme: &ThemeColors) -> egui::Response {
    let desired_size = egui::vec2(52.0, 26.0);
    let (rect, response) = ui.allocate_exact_size(desired_size, egui::Sense::click());
    let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    let tooltip = if is_dark {
        "Switch to Light Mode"
    } else {
        "Switch to Dark Mode"
    };
    let response = response.on_hover_text(tooltip);

    let t = ui.ctx().animate_bool_with_time(response.id, is_dark, 0.16);

    let track_light = egui::Color32::WHITE;
    let track_dark = egui::Color32::from_rgb(44, 42, 39); // #2C2A27
    let border_light = egui::Color32::from_rgb(200, 196, 190); // #C8C4BE
    let border_dark = egui::Color32::from_rgb(78, 74, 69); // #4E4A45

    let track_fill = lerp_color(track_light, track_dark, t);
    let mut track_border = lerp_color(border_light, border_dark, t);
    if response.hovered() {
        track_border = lerp_color(track_border, theme.text_muted, 0.35);
    }

    let radius = egui::CornerRadius::same(13);
    let painter = ui.painter();
    painter.rect_filled(rect, radius, track_fill);
    painter.rect_stroke(
        rect,
        radius,
        egui::Stroke::new(1.2_f32, track_border),
        egui::StrokeKind::Inside,
    );

    let cy = rect.center().y;
    let left_slot = egui::pos2(rect.left() + 13.0, cy);
    let right_slot = egui::pos2(rect.right() - 13.0, cy);

    if t > 0.05 {
        let sun_muted = lerp_color(track_fill, egui::Color32::from_rgb(140, 134, 126), t);
        draw_sun_icon(painter, left_slot, 5.4, sun_muted);
    }
    if t < 0.95 {
        let moon_muted = lerp_color(track_fill, egui::Color32::from_rgb(158, 152, 144), 1.0 - t);
        draw_moon_icon(painter, right_slot, 5.2, moon_muted, track_fill);
    }

    let knob_x = egui::lerp(left_slot.x..=right_slot.x, t);
    let knob_center = egui::pos2(knob_x, cy);
    painter.circle_filled(
        egui::pos2(knob_center.x, knob_center.y + 1.2),
        10.2,
        egui::Color32::from_rgba_unmultiplied(0, 0, 0, 20),
    );
    painter.circle_filled(
        egui::pos2(knob_center.x, knob_center.y + 0.6),
        9.9,
        egui::Color32::from_rgba_unmultiplied(0, 0, 0, 30),
    );
    let knob_fill = egui::Color32::WHITE;
    painter.circle_filled(knob_center, 9.8, knob_fill);
    painter.circle_stroke(
        knob_center,
        9.8,
        egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(214, 210, 203)),
    );

    let dark_icon = egui::Color32::from_rgb(34, 32, 30); // #22201E
    if t < 0.5 {
        let weight = (1.0 - t * 2.0).clamp(0.0, 1.0);
        let icon_col = lerp_color(knob_fill, dark_icon, weight);
        draw_sun_icon(painter, knob_center, 5.3, icon_col);
    } else {
        let weight = (t * 2.0 - 1.0).clamp(0.0, 1.0);
        let icon_col = lerp_color(knob_fill, dark_icon, weight);
        draw_moon_icon(painter, knob_center, 5.2, icon_col, knob_fill);
    }

    response
}

fn draw_pill_switch(
    ui: &mut egui::Ui,
    theme: &ThemeColors,
    rect: egui::Rect,
    id: egui::Id,
    is_on: bool,
    enabled: bool,
    hovered: bool,
) {
    let t = ui.ctx().animate_bool_with_time(id, is_on, 0.16);

    let track_off = egui::Color32::WHITE;
    let track_on = egui::Color32::from_rgb(77, 150, 98); // #4D9662
    let border_off = theme.power_border_off;
    let border_on = egui::Color32::from_rgb(67, 133, 86); // #438556

    let mut track_fill = lerp_color(track_off, track_on, t);
    let mut track_border = lerp_color(border_off, border_on, t);
    if !enabled {
        track_fill = lerp_color(track_fill, theme.bg_track, 0.45);
        track_border = lerp_color(track_border, theme.border_med, 0.45);
    } else if hovered {
        track_border = lerp_color(track_border, theme.text_muted, 0.25);
    }

    let radius = egui::CornerRadius::same(15);
    let painter = ui.painter();
    painter.rect_filled(rect, radius, track_fill);
    painter.rect_stroke(
        rect,
        radius,
        egui::Stroke::new(1.2_f32, track_border),
        egui::StrokeKind::Inside,
    );

    let cx = egui::lerp((rect.left() + 15.0)..=(rect.right() - 15.0), t);
    let cy = rect.center().y;
    painter.circle_filled(
        egui::pos2(cx, cy + 1.5),
        11.8,
        egui::Color32::from_rgba_unmultiplied(0, 0, 0, 18),
    );
    painter.circle_filled(
        egui::pos2(cx, cy + 0.8),
        11.5,
        egui::Color32::from_rgba_unmultiplied(0, 0, 0, 28),
    );
    let knob_fill = if enabled {
        egui::Color32::WHITE
    } else {
        egui::Color32::from_rgb(245, 244, 242)
    };
    painter.circle_filled(egui::pos2(cx, cy), 11.3, knob_fill);
    painter.circle_stroke(
        egui::pos2(cx, cy),
        11.3,
        egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(220, 217, 212)),
    );
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyRowAction {
    None,
    ToggleRecord,
    Secondary,
}

#[allow(clippy::too_many_arguments)]
pub fn render_hotkey_row(
    ui: &mut egui::Ui,
    theme: &ThemeColors,
    badge_label: Option<String>,
    description: &str,
    is_recording: bool,
    is_busy: bool,
    secondary_label: Option<&str>,
    empty_action_label: &str,
) -> HotkeyRowAction {
    let mut action = HotkeyRowAction::None;
    ui.horizontal(|ui| {
        let has_binding = badge_label.is_some();
        let (fill, border_col, text_color, strong, text) = if is_recording {
            (
                theme.accent_soft,
                theme.accent_border,
                theme.text_primary,
                true,
                badge_label.unwrap_or_else(|| "Listening...".to_string()),
            )
        } else {
            match badge_label {
                Some(lbl) => (
                    theme.bg_keycap,
                    theme.border_med,
                    theme.text_primary,
                    true,
                    lbl,
                ),
                None => (
                    theme.bg_callout,
                    theme.border_subtle,
                    theme.text_subtle,
                    false,
                    "No hotkey set".to_string(),
                ),
            }
        };

        let rt = if strong {
            text_bold(&text, 11.5, text_color)
        } else {
            text_regular(&text, 11.5, text_color)
        };
        let galley = egui::WidgetText::from(rt).into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            200.0,
            egui::TextStyle::Button,
        );
        let keycap_w = (galley.size().x + 16.0).max(34.0);
        let keycap_h = 24.0;
        let (cap_rect, _) =
            ui.allocate_exact_size(egui::vec2(keycap_w, keycap_h + 2.0), egui::Sense::hover());
        let face_rect =
            egui::Rect::from_min_size(cap_rect.min, egui::vec2(keycap_w, keycap_h));
        let bevel_rect = face_rect.translate(egui::vec2(0.0, 2.0));
        let painter = ui.painter();
        if has_binding || is_recording {
            painter.rect_filled(
                bevel_rect,
                egui::CornerRadius::same(6),
                if is_recording {
                    theme.accent_border
                } else {
                    theme.keycap_bevel
                },
            );
        }
        painter.rect_filled(face_rect, egui::CornerRadius::same(5), fill);
        painter.rect_stroke(
            face_rect,
            egui::CornerRadius::same(5),
            egui::Stroke::new(1.0_f32, border_col),
            egui::StrokeKind::Inside,
        );
        let text_pos = egui::pos2(
            face_rect.center().x - galley.size().x * 0.5,
            face_rect.center().y - galley.size().y * 0.5,
        );
        painter.galley(text_pos, galley, text_color);

        ui.label(text_regular(description, 12.5, theme.text_muted));

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if let Some(sec_lbl) = secondary_label.filter(|_| !is_recording) {
                if ui
                    .add_enabled(
                        !is_busy,
                        egui::Button::new(text_regular(sec_lbl, 11.5, theme.text_muted))
                            .fill(egui::Color32::TRANSPARENT)
                            .stroke(egui::Stroke::new(1.0_f32, theme.border_subtle))
                            .corner_radius(egui::CornerRadius::same(5))
                            .min_size(egui::vec2(50.0, 24.0)),
                    )
                    .clicked()
                {
                    action = HotkeyRowAction::Secondary;
                }
            }

            let action_label = if is_recording {
                "Press keys... (Esc)"
            } else if has_binding {
                "Change Hotkey"
            } else {
                empty_action_label
            };
            if ui
                .add_enabled(
                    !is_busy,
                    egui::Button::new(text_semibold(action_label, 11.5, theme.text_primary))
                        .fill(if is_recording {
                            theme.accent_soft
                        } else {
                            theme.btn_sec_bg
                        })
                        .stroke(egui::Stroke::new(
                            1.0_f32,
                            if is_recording {
                                theme.accent_border
                            } else {
                                theme.border_med
                            },
                        ))
                        .corner_radius(egui::CornerRadius::same(5))
                        .min_size(egui::vec2(102.0, 24.0)),
                )
                .clicked()
            {
                action = HotkeyRowAction::ToggleRecord;
            }
        });
    });
    action
}

#[allow(clippy::too_many_arguments)]
fn switch_row_widget(
    ui: &mut egui::Ui,
    theme: &ThemeColors,
    pill_id: egui::Id,
    height: f32,
    font_size: f32,
    bold: bool,
    label: &str,
    is_on: bool,
    enabled: bool,
    show_spinner: bool,
) -> egui::Response {
    let width = ui.available_width();
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, height), sense);
    let response = if enabled {
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        response
    };

    let (box_fill, box_border) = if enabled && response.is_pointer_button_down_on() {
        (theme.bg_callout_active, theme.border_med)
    } else if enabled && response.hovered() {
        (theme.bg_callout_hover, theme.border_med)
    } else {
        (theme.bg_callout, theme.border_subtle)
    };

    let box_radius = egui::CornerRadius::same(8);
    ui.painter().rect_filled(rect, box_radius, box_fill);
    ui.painter().rect_stroke(
        rect,
        box_radius,
        egui::Stroke::new(1.0_f32, box_border),
        egui::StrokeKind::Inside,
    );

    let text_left = rect.left() + 14.0 + if show_spinner { 24.0 } else { 0.0 };
    let switch_rect = egui::Rect::from_center_size(
        egui::pos2(rect.right() - 12.0 - 27.0, rect.center().y),
        egui::vec2(54.0, 30.0),
    );

    if show_spinner {
        let spinner_rect = egui::Rect::from_center_size(
            egui::pos2(rect.left() + 22.0, rect.center().y),
            egui::vec2(16.0, 16.0),
        );
        ui.put(spinner_rect, egui::Spinner::new().size(15.0));
    }

    let text_color = if enabled {
        theme.text_primary
    } else {
        theme.text_muted
    };
    let avail_text_w = (switch_rect.left() - 10.0 - text_left).max(40.0);
    let label_rt = if bold {
        text_bold(label, font_size, text_color)
    } else {
        text_semibold(label, font_size, text_color)
    };
    let galley = egui::WidgetText::from(label_rt).into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        avail_text_w,
        egui::TextStyle::Button,
    );
    let text_pos = egui::pos2(text_left, rect.center().y - galley.size().y * 0.5);
    ui.painter().galley(text_pos, galley, text_color);

    draw_pill_switch(
        ui,
        theme,
        switch_rect,
        pill_id,
        is_on,
        enabled,
        response.hovered(),
    );

    response
}

pub fn power_switch_row(
    ui: &mut egui::Ui,
    theme: &ThemeColors,
    label: &str,
    is_on: bool,
    enabled: bool,
    show_spinner: bool,
) -> egui::Response {
    switch_row_widget(
        ui,
        theme,
        egui::Id::new("power_toggle_switch"),
        48.0,
        15.5,
        true,
        label,
        is_on,
        enabled,
        show_spinner,
    )
}

pub fn inline_switch_row(
    ui: &mut egui::Ui,
    theme: &ThemeColors,
    pill_id: egui::Id,
    label: &str,
    is_on: bool,
    enabled: bool,
) -> egui::Response {
    let width = ui.available_width();
    let height = 38.0;
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, height), sense);
    let response = if enabled {
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        response
    };

    if enabled && response.is_pointer_button_down_on() {
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(7), theme.bg_callout_active);
    } else if enabled && response.hovered() {
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(7), theme.bg_callout_hover);
    }

    let text_left = rect.left() + 6.0;
    let switch_rect = egui::Rect::from_center_size(
        egui::pos2(rect.right() - 6.0 - 27.0, rect.center().y),
        egui::vec2(54.0, 30.0),
    );
    let text_color = if enabled {
        theme.text_primary
    } else {
        theme.text_subtle
    };
    let avail_text_w = (switch_rect.left() - 10.0 - text_left).max(40.0);
    let galley = egui::WidgetText::from(text_semibold(label, 13.5, text_color)).into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        avail_text_w,
        egui::TextStyle::Button,
    );
    let text_pos = egui::pos2(text_left, rect.center().y - galley.size().y * 0.5);
    ui.painter().galley(text_pos, galley, text_color);

    draw_pill_switch(
        ui,
        theme,
        switch_rect,
        pill_id,
        is_on,
        enabled,
        response.hovered(),
    );

    response
}

pub fn chip_button(
    ui: &mut egui::Ui,
    theme: &ThemeColors,
    label: &str,
    selected: bool,
    enabled: bool,
    min_size: egui::Vec2,
    font_size: f32,
) -> egui::Response {
    let text_col = if !enabled {
        theme.text_subtle
    } else if selected {
        theme.text_primary
    } else {
        theme.text_muted
    };
    let text = if selected {
        text_bold(label, font_size, text_col)
    } else {
        text_semibold(label, font_size, text_col)
    };
    let (fill, hover_fill, stroke_color) = if selected {
        (theme.accent_soft, theme.accent_soft, theme.accent_border)
    } else {
        (
            egui::Color32::TRANSPARENT,
            theme.bg_callout_hover,
            theme.border_subtle,
        )
    };
    ui.scope(|ui| {
        ui.visuals_mut().widgets.hovered.bg_fill = hover_fill;
        ui.visuals_mut().widgets.hovered.bg_stroke = egui::Stroke::new(
            1.0_f32,
            if selected {
                theme.accent_border
            } else {
                theme.border_med
            },
        );
        ui.add_enabled(
            enabled,
            egui::Button::new(text)
                .fill(fill)
                .stroke(egui::Stroke::new(1.0_f32, stroke_color))
                .corner_radius(egui::CornerRadius::same(6))
                .min_size(min_size),
        )
    })
    .inner
}

pub fn primary_button(
    ui: &mut egui::Ui,
    theme: &ThemeColors,
    label: &str,
    enabled: bool,
    min_size: egui::Vec2,
    font_size: f32,
) -> egui::Response {
    let (fill, hover_fill, text_col, stroke) = if enabled {
        (
            theme.accent_fill,
            theme.accent_hover,
            theme.accent_text,
            egui::Stroke::NONE,
        )
    } else {
        (
            theme.btn_sec_bg,
            theme.btn_sec_bg,
            theme.text_subtle,
            egui::Stroke::new(1.0_f32, theme.border_med),
        )
    };
    let rt = if font_size >= 13.5 {
        text_bold(label, font_size, text_col)
    } else {
        text_semibold(label, font_size, text_col)
    };
    ui.scope(|ui| {
        ui.visuals_mut().widgets.hovered.bg_fill = hover_fill;
        ui.visuals_mut().widgets.active.bg_fill = fill;
        ui.add_enabled(
            enabled,
            egui::Button::new(rt)
                .fill(fill)
                .stroke(stroke)
                .corner_radius(egui::CornerRadius::same(7))
                .min_size(min_size),
        )
    })
    .inner
}

pub fn secondary_button(
    ui: &mut egui::Ui,
    theme: &ThemeColors,
    text: &str,
    height: f32,
) -> egui::Response {
    let w = ui.available_width();
    let btn = egui::Button::new(text_semibold(text, 13.5, theme.text_primary))
        .fill(theme.btn_sec_bg)
        .stroke(egui::Stroke::new(1.0_f32, theme.border_med))
        .corner_radius(egui::CornerRadius::same(8))
        .min_size(egui::vec2(w, height));
    ui.scope(|ui| {
        ui.visuals_mut().widgets.hovered.bg_fill = theme.btn_sec_hover;
        ui.visuals_mut().widgets.active.bg_fill = theme.btn_sec_bg;
        ui.add(btn)
    })
    .inner
}

#[allow(dead_code)]
pub fn collapsible_section_header(
    ui: &mut egui::Ui,
    theme: &ThemeColors,
    title: &str,
    summary: &str,
    expanded: bool,
    interactive: bool,
) -> egui::Response {
    let width = ui.available_width();
    let height = 28.0;
    let sense = if interactive {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, height), sense);
    let response = if interactive {
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        response
    };

    if interactive && response.is_pointer_button_down_on() {
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(6), theme.bg_callout_active);
    } else if interactive && response.hovered() {
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(6), theme.bg_callout_hover);
    }

    let painter = ui.painter();
    let chev_center = egui::pos2(rect.left() + 8.0, rect.center().y);
    let chev_pts = if expanded {
        vec![
            egui::pos2(chev_center.x - 4.0, chev_center.y - 2.5),
            egui::pos2(chev_center.x + 4.0, chev_center.y - 2.5),
            egui::pos2(chev_center.x, chev_center.y + 3.0),
        ]
    } else {
        vec![
            egui::pos2(chev_center.x - 2.5, chev_center.y - 4.0),
            egui::pos2(chev_center.x + 3.0, chev_center.y),
            egui::pos2(chev_center.x - 2.5, chev_center.y + 4.0),
        ]
    };
    painter.add(egui::Shape::convex_polygon(
        chev_pts,
        theme.text_muted,
        egui::Stroke::NONE,
    ));

    let title_x = rect.left() + 18.0;
    let title_galley = egui::WidgetText::from(text_bold(title, 14.0, theme.text_primary))
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            (width * 0.6).max(60.0),
            egui::TextStyle::Button,
        );
    painter.galley(
        egui::pos2(title_x, rect.center().y - title_galley.size().y * 0.5),
        title_galley.clone(),
        theme.text_primary,
    );

    let summary_max_w = (rect.right() - 6.0 - (title_x + title_galley.size().x + 10.0)).max(24.0);
    if !summary.is_empty() && summary_max_w > 24.0 {
        let sum_galley =
            egui::WidgetText::from(text_regular(summary, 11.5, theme.text_muted)).into_galley(
                ui,
                Some(egui::TextWrapMode::Truncate),
                summary_max_w,
                egui::TextStyle::Body,
            );
        painter.galley(
            egui::pos2(
                rect.right() - 4.0 - sum_galley.size().x,
                rect.center().y - sum_galley.size().y * 0.5,
            ),
            sum_galley,
            theme.text_muted,
        );
    }

    response
}

pub fn apply_theme_visuals(ctx: &egui::Context, dark_mode: bool) {
    let theme = ThemeColors::for_mode(dark_mode);
    let mut v = if dark_mode {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    v.window_fill = theme.bg_window;
    v.panel_fill = theme.bg_window;
    v.extreme_bg_color = theme.bg_input;
    v.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0_f32, theme.text_primary);
    v.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0_f32, theme.border_subtle);
    v.widgets.inactive.bg_fill = theme.bg_input;
    v.widgets.inactive.weak_bg_fill = theme.bg_input;
    v.widgets.inactive.fg_stroke = egui::Stroke::new(1.0_f32, theme.text_primary);
    v.widgets.inactive.bg_stroke = egui::Stroke::new(1.0_f32, theme.border_med);
    v.widgets.inactive.corner_radius = egui::CornerRadius::same(6);
    v.widgets.hovered.fg_stroke = egui::Stroke::new(1.0_f32, theme.text_primary);
    v.widgets.hovered.bg_stroke = egui::Stroke::new(1.0_f32, theme.border_med);
    v.widgets.active.fg_stroke = egui::Stroke::new(1.0_f32, theme.text_primary);
    v.widgets.active.bg_stroke = egui::Stroke::new(1.2_f32, theme.accent_fill);
    v.selection.bg_fill = theme.selection_bg;
    v.selection.stroke = egui::Stroke::new(1.0_f32, theme.accent_border);
    ctx.set_visuals(v);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_ttc_face_index_handles_truncated_and_matches_weights() {
        assert_eq!(find_ttc_face_index(b"", &[400]), None);
        assert_eq!(find_ttc_face_index(b"ttcf\x00\x01\x00\x00\xff\xff\xff\xff", &[400]), None);

        // Minimal synthetic TTC with 2 upright normal-width faces: face 0 = weight 500, face 1 = weight 600
        let mut buf = vec![0u8; 256];
        buf[0..4].copy_from_slice(b"ttcf");
        buf[8..12].copy_from_slice(&2u32.to_be_bytes());
        buf[12..16].copy_from_slice(&32u32.to_be_bytes());
        buf[16..20].copy_from_slice(&144u32.to_be_bytes());

        // Face 0 at 32 -> OS/2 at 64
        buf[32..36].copy_from_slice(&[0x00, 0x01, 0x00, 0x00]);
        buf[36..38].copy_from_slice(&1u16.to_be_bytes());
        buf[44..48].copy_from_slice(b"OS/2");
        buf[52..56].copy_from_slice(&64u32.to_be_bytes());
        buf[56..60].copy_from_slice(&64u32.to_be_bytes());
        buf[64 + 4..64 + 6].copy_from_slice(&500u16.to_be_bytes());
        buf[64 + 6..64 + 8].copy_from_slice(&5u16.to_be_bytes());

        // Face 1 at 144 -> OS/2 at 176
        buf[144..148].copy_from_slice(&[0x00, 0x01, 0x00, 0x00]);
        buf[148..150].copy_from_slice(&1u16.to_be_bytes());
        buf[156..160].copy_from_slice(b"OS/2");
        buf[164..168].copy_from_slice(&176u32.to_be_bytes());
        buf[168..172].copy_from_slice(&64u32.to_be_bytes());
        buf[176 + 4..176 + 6].copy_from_slice(&600u16.to_be_bytes());
        buf[176 + 6..176 + 8].copy_from_slice(&5u16.to_be_bytes());

        assert_eq!(find_ttc_face_index(&buf, &[600, 500]), Some(1));
        assert_eq!(find_ttc_face_index(&buf, &[700]), None);
    }

    #[test]
    fn install_fonts_registers_weights_and_layouts_text() {
        let ctx = egui::Context::default();
        install_fonts(&ctx);

        let theme = ThemeColors::dark();
        let mut family_checks = (false, false, false);
        let mut rects = Vec::new();

        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.fonts(|fonts| {
                    let families = fonts.families();
                    family_checks.0 = families.contains(&egui::FontFamily::Proportional);
                    family_checks.1 = families.contains(&family_semibold());
                    family_checks.2 = families.contains(&family_bold());
                });
                rects.push(ui.label(text_regular("Regular sample", 12.5, theme.text_muted)).rect);
                rects.push(ui.label(text_semibold("SemiBold sample", 13.0, theme.text_primary)).rect);
                rects.push(ui.label(text_bold("Bold sample", 15.0, theme.text_primary)).rect);
                rects.push(
                    ui.label(heading_with_subtitle(
                        "Model Download Link",
                        "(Hugging Face GGUF)",
                        15.0,
                        12.0,
                        &theme,
                    ))
                    .rect,
                );
                let _ = segmented_tabs(
                    ui,
                    &theme,
                    egui::Id::new("test_tabs"),
                    &["Live Fix", "Review Docs", "Ignore Words"],
                    0,
                );
                let _ = status_pill(
                    ui,
                    &theme,
                    theme.dot_ready,
                    "Ready",
                    false,
                    true,
                    true,
                    "Click to unload",
                );
                let _ = settings_gear_button(ui, false, &theme);
                let sw_rect = inline_switch_row(
                    ui,
                    &theme,
                    egui::Id::new("test_inline_sw"),
                    "Fix wrong words (context)",
                    true,
                    true,
                )
                .rect;
                let btn_rect = primary_button(
                    ui,
                    &theme,
                    "Add",
                    true,
                    egui::vec2(74.0, 28.0),
                    12.5,
                )
                .rect;
                let hdr_rect = collapsible_section_header(
                    ui,
                    &theme,
                    "Model & Storage",
                    "GPU · Auto · 2.52 GB",
                    false,
                    true,
                )
                .rect;
                rects.push(sw_rect);
                rects.push(btn_rect);
                rects.push(hdr_rect);
            });
        });

        assert_eq!(family_checks, (true, true, true));
        assert_eq!(rects.len(), 7);
        for r in rects {
            assert!(r.width() > 0.0 && r.height() > 0.0, "expected non-zero rect, got {r:?}");
        }
    }
}
