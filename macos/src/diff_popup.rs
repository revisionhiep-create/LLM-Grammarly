use std::ffi::{c_char, CString};
use std::sync::{Arc, Mutex};

use crate::config::DiffPopupDismiss;
use crate::doc_review::{compute_word_diff, DiffOp};
use crate::llm::TokenLimitKind;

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
            "This text exceeds Live Fix's token limit. Try reviewing less text, switching to Highlight (selection) mode, or using Review Docs."
        }
        (TokenLimitKind::InputTooLong, true) => {
            "This selection exceeds Live Fix's token limit. Try highlighting a shorter section or using Review Docs."
        }
        (TokenLimitKind::OutputTruncated, false) => {
            "Live Fix hit its token limit before finishing. Try reviewing less text, switching to Highlight (selection) mode, or using Review Docs."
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

#[allow(dead_code)]
pub fn diff_popup_header_left(change_count: usize, undo_shortcut: &str) -> String {
    let count_lbl = if change_count == 1 {
        "1 fix".to_string()
    } else {
        format!("{change_count} fixes")
    };
    format!("{count_lbl} · {undo_shortcut} to undo")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffSegmentKind {
    Equal = 0,
    Delete = 1,
    Insert = 2,
    #[allow(dead_code)]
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

static EXPAND_CALLBACK: Mutex<Option<Arc<dyn Fn() + Send + Sync>>> = Mutex::new(None);

extern "C" fn macos_diff_expand_trampoline() {
    let cb = EXPAND_CALLBACK
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(Arc::clone));
    if let Some(cb) = cb {
        cb();
    }
}

#[repr(C)]
struct MacDiffSegment {
    kind: u8,
    text: *const c_char,
}

extern "C" {
    fn macos_diff_popup_set_expand_callback(cb: Option<extern "C" fn()>);
    fn macos_diff_popup_show(
        segments: *const MacDiffSegment,
        page_lens: *const usize,
        page_count: usize,
        change_count: usize,
        duration_ms: u64,
        dark_mode: bool,
        original_utf8: *const c_char,
        source_pid: i32,
    );
    fn macos_diff_popup_show_notice(
        tone: u8,
        title_utf8: *const c_char,
        message_utf8: *const c_char,
        duration_ms: u64,
        dark_mode: bool,
        source_pid: i32,
    );
    fn macos_diff_popup_dismiss();
}

pub struct DiffPopupHandle;

impl DiffPopupHandle {
    pub fn new(on_expand: Arc<dyn Fn() + Send + Sync>) -> Self {
        if let Ok(mut guard) = EXPAND_CALLBACK.lock() {
            *guard = Some(on_expand);
        }
        unsafe {
            macos_diff_popup_set_expand_callback(Some(macos_diff_expand_trampoline));
        }
        Self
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
        let duration_ms = dismiss_mode.resolve_duration_ms(diff.duration_ms).unwrap_or(0);
        let Ok(c_orig) = CString::new(original.replace('\0', "")) else {
            return;
        };
        let total_segs: usize = diff.pages.iter().map(|p| p.segments.len()).sum();
        let mut c_strings: Vec<CString> = Vec::with_capacity(total_segs);
        let mut seg_kinds: Vec<u8> = Vec::with_capacity(total_segs);
        let mut page_lens: Vec<usize> = Vec::with_capacity(diff.pages.len());

        for page in &diff.pages {
            page_lens.push(page.segments.len());
            for seg in &page.segments {
                let Ok(cs) = CString::new(seg.text.replace('\0', "")) else {
                    return;
                };
                c_strings.push(cs);
                seg_kinds.push(seg.kind as u8);
            }
        }

        let mut ffi_segs: Vec<MacDiffSegment> = Vec::with_capacity(c_strings.len());
        for (kind, cs) in seg_kinds.into_iter().zip(c_strings.iter()) {
            ffi_segs.push(MacDiffSegment {
                kind,
                text: cs.as_ptr(),
            });
        }
        unsafe {
            macos_diff_popup_show(
                ffi_segs.as_ptr(),
                page_lens.as_ptr(),
                page_lens.len(),
                diff.change_count,
                duration_ms,
                dark_mode,
                c_orig.as_ptr(),
                source_window as i32,
            );
        }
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
        let duration_ms = dismiss_mode.resolve_duration_ms(default_duration_ms).unwrap_or(0);
        let Ok(c_title) = CString::new(title.replace('\0', "")) else {
            return;
        };
        let Ok(c_message) = CString::new(message.replace('\0', "")) else {
            return;
        };
        unsafe {
            macos_diff_popup_show_notice(
                tone as u8,
                c_title.as_ptr(),
                c_message.as_ptr(),
                duration_ms,
                dark_mode,
                source_window as i32,
            );
        }
    }

    pub fn dismiss(&self) {
        unsafe {
            macos_diff_popup_dismiss();
        }
    }

    pub fn shutdown(&mut self) {
        unsafe {
            macos_diff_popup_set_expand_callback(None);
        }
        if let Ok(mut guard) = EXPAND_CALLBACK.lock() {
            *guard = None;
        }
        self.dismiss();
    }
}

impl Drop for DiffPopupHandle {
    fn drop(&mut self) {
        self.shutdown();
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
    fn format_token_count_and_limit_messages_cover_all_modes() {
        assert_eq!(format_token_count(0), "0");
        assert_eq!(format_token_count(999), "999");
        assert_eq!(format_token_count(1550), "1,550");
        assert_eq!(format_token_count(1234567), "1,234,567");

        let (title, body) =
            format_token_limit_popup_message(TokenLimitKind::InputTooLong, 1840, 1550, false);
        assert_eq!(title, "Text too long (1,840 / ~1,550 tokens)");
        assert!(body.contains("Highlight (selection) mode"));
        assert!(body.contains("reviewing less text"));

        let (title_hl, body_hl) =
            format_token_limit_popup_message(TokenLimitKind::InputTooLong, 1840, 1550, true);
        assert_eq!(title_hl, "Text too long (1,840 / ~1,550 tokens)");
        assert!(body_hl.contains("highlighting a shorter section"));
        assert!(!body_hl.contains("switching to Highlight"));

        let (title_trunc, body_trunc) =
            format_token_limit_popup_message(TokenLimitKind::OutputTruncated, 1200, 1550, false);
        assert_eq!(title_trunc, "Text too long (1,200 / ~1,550 tokens)");
        assert!(body_trunc.contains("hit its token limit"));
        assert!(body_trunc.contains("Highlight (selection) mode"));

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

        assert_eq!(diff_popup_header_left(1, "Cmd+Z"), "1 fix · Cmd+Z to undo");
        assert_eq!(
            diff_popup_header_left(4, "Cmd+Z"),
            "4 fixes · Cmd+Z to undo"
        );
    }
}
