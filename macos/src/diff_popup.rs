use std::ffi::{c_char, CString};

use crate::config::DiffPopupDismiss;
use crate::doc_review::{compute_word_diff, DiffOp};

const MAX_SNIPPET_CHARS: usize = 280;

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
pub struct CompactDiff {
    pub segments: Vec<DiffSegment>,
    pub change_count: usize,
    pub duration_ms: u64,
}

fn normalize_for_popup(s: &str) -> String {
    s.replace("\r\n", " ").replace(['\r', '\n', '\t'], " ")
}

fn word_chunk_ranges(s: &str) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut start: Option<usize> = None;
    for (idx, ch) in s.char_indices() {
        if ch.is_whitespace() {
            if let Some(st) = start.take() {
                ranges.push((st, idx));
            }
        } else if start.is_none() {
            start = Some(idx);
        }
    }
    if let Some(st) = start {
        ranges.push((st, s.len()));
    }
    ranges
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

pub fn build_compact_diff_runs(original: &str, fixed: &str) -> CompactDiff {
    let orig_norm = normalize_for_popup(original);
    let fixed_norm = normalize_for_popup(fixed);
    let ops = compute_word_diff(&orig_norm, &fixed_norm);

    let mut change_count = 0usize;
    let mut in_change = false;
    for op in &ops {
        match op {
            DiffOp::Equal(_) => in_change = false,
            DiffOp::Delete(_) | DiffOp::Insert(_) => {
                if !in_change {
                    change_count += 1;
                    in_change = true;
                }
            }
        }
    }

    if change_count == 0 {
        return CompactDiff {
            segments: Vec::new(),
            change_count: 0,
            duration_ms: 0,
        };
    }

    let mut segments: Vec<DiffSegment> = Vec::new();
    let last_idx = ops.len().saturating_sub(1);
    for (idx, op) in ops.iter().enumerate() {
        match op {
            DiffOp::Equal(s) => {
                let chunks = word_chunk_ranges(s);
                let is_leading = idx == 0;
                let is_trailing = idx == last_idx;
                if is_leading && chunks.len() > 4 {
                    let keep_from = chunks[chunks.len() - 3].0;
                    push_segment(&mut segments, DiffSegmentKind::Ellipsis, "… ");
                    push_segment(&mut segments, DiffSegmentKind::Equal, &s[keep_from..]);
                } else if is_trailing && chunks.len() > 4 {
                    let keep_to = chunks[2].1;
                    push_segment(&mut segments, DiffSegmentKind::Equal, &s[..keep_to]);
                    push_segment(&mut segments, DiffSegmentKind::Ellipsis, " …");
                } else if !is_leading && !is_trailing && chunks.len() > 7 {
                    let first_to = chunks[2].1;
                    let last_from = chunks[chunks.len() - 3].0;
                    push_segment(&mut segments, DiffSegmentKind::Equal, &s[..first_to]);
                    push_segment(&mut segments, DiffSegmentKind::Ellipsis, " … ");
                    push_segment(&mut segments, DiffSegmentKind::Equal, &s[last_from..]);
                } else {
                    push_segment(&mut segments, DiffSegmentKind::Equal, s);
                }
            }
            DiffOp::Delete(s) => emit_trimmed_edit_segment(&mut segments, DiffSegmentKind::Delete, s),
            DiffOp::Insert(s) => emit_trimmed_edit_segment(&mut segments, DiffSegmentKind::Insert, s),
        }
    }

    if !segments
        .iter()
        .any(|s| matches!(s.kind, DiffSegmentKind::Delete | DiffSegmentKind::Insert))
    {
        return CompactDiff {
            segments: Vec::new(),
            change_count: 0,
            duration_ms: 0,
        };
    }

    let mut capped: Vec<DiffSegment> = Vec::with_capacity(segments.len());
    let mut used_chars = 0usize;
    let mut truncated = false;
    for seg in segments {
        let len_chars = seg.text.chars().count();
        if used_chars + len_chars <= MAX_SNIPPET_CHARS {
            used_chars += len_chars;
            push_segment(&mut capped, seg.kind, &seg.text);
        } else {
            let avail = MAX_SNIPPET_CHARS.saturating_sub(used_chars);
            if used_chars == 0 {
                let prefix: String = seg.text.chars().take(MAX_SNIPPET_CHARS).collect();
                push_segment(&mut capped, seg.kind, prefix.trim_end());
                truncated = true;
            } else if seg.kind == DiffSegmentKind::Equal && avail > 2 {
                let prefix: String = seg.text.chars().take(avail).collect();
                let trimmed = prefix.trim_end();
                if !trimmed.is_empty() {
                    push_segment(&mut capped, DiffSegmentKind::Equal, trimmed);
                }
                truncated = true;
            } else {
                truncated = true;
            }
            break;
        }
    }
    if truncated {
        push_segment(&mut capped, DiffSegmentKind::Ellipsis, " …");
    }

    let duration_ms = (4000u64 + (change_count.saturating_sub(1) as u64) * 600).clamp(4000, 8000);
    CompactDiff {
        segments: capped,
        change_count,
        duration_ms,
    }
}

#[repr(C)]
struct MacDiffSegment {
    kind: u8,
    text: *const c_char,
}

extern "C" {
    fn macos_diff_popup_show(
        segments: *const MacDiffSegment,
        segment_count: usize,
        change_count: usize,
        duration_ms: u64,
        dark_mode: bool,
        original_utf8: *const c_char,
        source_pid: i32,
    );
    fn macos_diff_popup_dismiss();
}

pub struct DiffPopupHandle;

impl DiffPopupHandle {
    pub fn new() -> Self {
        Self
    }

    pub fn show(
        &self,
        original: String,
        fixed: String,
        dark_mode: bool,
        source_window: isize,
        dismiss_mode: DiffPopupDismiss,
    ) {
        let diff = build_compact_diff_runs(&original, &fixed);
        if diff.change_count == 0 || diff.segments.is_empty() {
            return;
        }
        let duration_ms = dismiss_mode.resolve_duration_ms(diff.duration_ms).unwrap_or(0);
        let Ok(c_orig) = CString::new(original.replace('\0', "")) else {
            return;
        };
        let mut c_strings: Vec<CString> = Vec::with_capacity(diff.segments.len());
        let mut ffi_segs: Vec<MacDiffSegment> = Vec::with_capacity(diff.segments.len());
        for seg in &diff.segments {
            let Ok(cs) = CString::new(seg.text.replace('\0', "")) else {
                return;
            };
            c_strings.push(cs);
        }
        for (seg, cs) in diff.segments.iter().zip(c_strings.iter()) {
            ffi_segs.push(MacDiffSegment {
                kind: seg.kind as u8,
                text: cs.as_ptr(),
            });
        }
        unsafe {
            macos_diff_popup_show(
                ffi_segs.as_ptr(),
                ffi_segs.len(),
                diff.change_count,
                duration_ms,
                dark_mode,
                c_orig.as_ptr(),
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

    fn rendered(diff: &CompactDiff) -> String {
        diff.segments.iter().map(|s| s.text.as_str()).collect()
    }

    #[test]
    fn compact_diff_single_replacement_and_missing_word_insertion() {
        let d = build_compact_diff_runs(
            "can you me the file tonite",
            "can you send me the file tonight",
        );
        assert_eq!(d.change_count, 2);
        assert_eq!(d.duration_ms, 4600);
        assert!(d
            .segments
            .iter()
            .any(|s| s.kind == DiffSegmentKind::Insert && s.text == "send"));
        assert!(d
            .segments
            .iter()
            .any(|s| s.kind == DiffSegmentKind::Delete && s.text == "tonite"));
        assert!(d
            .segments
            .iter()
            .any(|s| s.kind == DiffSegmentKind::Insert && s.text == "tonight"));
    }

    #[test]
    fn compact_diff_collapses_long_unchanged_context_with_ellipsis() {
        let orig = "one two three four five six seven teh report eight nine ten eleven twelve thirteen fourteen fifteen sixteen dog seventeen eighteen nineteen twenty twentyone";
        let fix = "one two three four five six seven the report eight nine ten eleven twelve thirteen fourteen fifteen sixteen cat seventeen eighteen nineteen twenty twentyone";
        let d = build_compact_diff_runs(orig, fix);
        let text = rendered(&d);
        assert_eq!(d.change_count, 2);
        assert!(text.starts_with("… "));
        assert!(text.ends_with(" …"));
        assert!(text.contains(" … "));
        assert!(!text.contains("eleven twelve"));
    }

    #[test]
    fn compact_diff_caps_very_long_diffs_and_scales_duration() {
        let mut orig = Vec::new();
        let mut fix = Vec::new();
        for i in 0..40 {
            orig.push(format!("wrd{i}"));
            fix.push(format!("word{i}"));
        }
        let d = build_compact_diff_runs(&orig.join(" "), &fix.join(" "));
        let text = rendered(&d);
        assert!(text.chars().count() <= MAX_SNIPPET_CHARS + 4);
        assert!(text.ends_with(" …"));
        assert!(d.duration_ms <= 8000 && d.duration_ms >= 4000);
    }

    #[test]
    fn compact_diff_returns_zero_changes_for_identical_text() {
        let d = build_compact_diff_runs("No changes needed.", "No changes needed.");
        assert_eq!(d.change_count, 0);
        assert!(d.segments.is_empty());
        assert_eq!(d.duration_ms, 0);
    }

    #[test]
    fn compact_diff_does_not_double_spaces_around_deleted_whitespace() {
        let d = build_compact_diff_runs(
            "Set power pdf as  default printer",
            "Set Power PDF as the default printer",
        );
        let text = rendered(&d);
        assert!(!text.contains("  "), "unexpected double space in {text:?}");
        assert!(d
            .segments
            .iter()
            .any(|s| s.kind == DiffSegmentKind::Insert && s.text == "the"));
    }

    #[test]
    fn compact_diff_skips_pure_whitespace_only_changes() {
        let d = build_compact_diff_runs("hello  world", "hello world");
        assert_eq!(d.change_count, 0);
        assert!(d.segments.is_empty());
        assert_eq!(d.duration_ms, 0);
    }
}
