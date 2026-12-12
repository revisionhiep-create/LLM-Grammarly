use anyhow::{bail, Context, Result};
use eframe::egui;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use crate::backup::{atomic_save_new_file, atomic_save_with_backup};
use crate::docx::{read_docx, validate_docx, write_patched_docx, DocxDocument};
use crate::llm::{check_output_sanity, LlmHandle, PromptMode, TextFixer};

const TARGET_BATCH_WORDS: usize = 260;
const MAX_BATCH_WORDS: usize = 350;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocFormat {
    Txt,
    Markdown,
    Docx,
}

impl DocFormat {
    pub fn from_path(path: &Path) -> Result<Self> {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        match ext.as_str() {
            "txt" => Ok(Self::Txt),
            "md" | "markdown" => Ok(Self::Markdown),
            "docx" => Ok(Self::Docx),
            _ => bail!("Unsupported file type. Supported formats: .txt, .md, .docx"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Txt => "TXT",
            Self::Markdown => "MD",
            Self::Docx => "DOCX",
        }
    }

    pub fn default_extension(self) -> &'static str {
        match self {
            Self::Txt => "txt",
            Self::Markdown => "md",
            Self::Docx => "docx",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReviewScope {
    #[default]
    OneBatch,
    WholeFile,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReviewDecision {
    #[default]
    Pending,
    Accepted,
    Rejected,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffOp {
    Equal(String),
    Delete(String),
    Insert(String),
}

#[derive(Debug, Clone)]
pub enum TextPiece {
    Passthrough(String),
    Editable(usize),
}

#[derive(Debug, Clone)]
pub struct ReviewItem {
    pub id: usize,
    pub docx_key: Option<(usize, usize)>,
    pub original: String,
    pub suggested: Option<String>,
    pub diff_ops: Vec<DiffOp>,
    pub decision: ReviewDecision,
    pub length_delta_pct: Option<f32>,
    pub error: Option<String>,
}

impl ReviewItem {
    pub fn has_change(&self) -> bool {
        self.suggested
            .as_deref()
            .is_some_and(|s| s != self.original)
    }
}

#[derive(Debug, Clone)]
pub struct ReviewBatch {
    pub item_indices: Vec<usize>,
    pub word_count: usize,
}

#[derive(Debug, Clone)]
pub struct LoadedDocument {
    pub path: PathBuf,
    pub format: DocFormat,
    pub pieces: Vec<TextPiece>,
    pub docx: Option<DocxDocument>,
    pub items: Vec<ReviewItem>,
    pub batches: Vec<ReviewBatch>,
    pub had_crlf: bool,
}

impl LoadedDocument {
    pub fn load(path: PathBuf) -> Result<Self> {
        let format = DocFormat::from_path(&path)?;
        match format {
            DocFormat::Txt => {
                let raw = fs::read_to_string(&path)
                    .with_context(|| format!("Failed to read UTF-8 text file {}", path.display()))?;
                let had_crlf = raw.contains("\r\n");
                let normalized = raw.replace("\r\n", "\n");
                let (pieces, items) = parse_txt_pieces(&normalized);
                let batches = build_batches(&items);
                Ok(Self {
                    path,
                    format,
                    pieces,
                    docx: None,
                    items,
                    batches,
                    had_crlf,
                })
            }
            DocFormat::Markdown => {
                let raw = fs::read_to_string(&path)
                    .with_context(|| format!("Failed to read UTF-8 Markdown file {}", path.display()))?;
                let had_crlf = raw.contains("\r\n");
                let normalized = raw.replace("\r\n", "\n");
                let (pieces, items) = parse_markdown_pieces(&normalized);
                let batches = build_batches(&items);
                Ok(Self {
                    path,
                    format,
                    pieces,
                    docx: None,
                    items,
                    batches,
                    had_crlf,
                })
            }
            DocFormat::Docx => {
                let docx = read_docx(&path)?;
                let items: Vec<ReviewItem> = docx
                    .segments
                    .iter()
                    .enumerate()
                    .map(|(id, seg)| ReviewItem {
                        id,
                        docx_key: Some((seg.para_index, seg.seg_index)),
                        original: seg.text.clone(),
                        suggested: None,
                        diff_ops: Vec::new(),
                        decision: ReviewDecision::Pending,
                        length_delta_pct: None,
                        error: None,
                    })
                    .collect();
                let batches = build_batches(&items);
                Ok(Self {
                    path,
                    format,
                    pieces: Vec::new(),
                    docx: Some(docx),
                    items,
                    batches,
                    had_crlf: false,
                })
            }
        }
    }

    pub fn render_text_output(&self) -> String {
        let mut out = String::new();
        for piece in &self.pieces {
            match piece {
                TextPiece::Passthrough(s) => out.push_str(s),
                TextPiece::Editable(idx) => {
                    let item = &self.items[*idx];
                    if item.decision == ReviewDecision::Accepted {
                        if let Some(sug) = item.suggested.as_deref() {
                            out.push_str(sug);
                            continue;
                        }
                    }
                    out.push_str(&item.original);
                }
            }
        }
        if self.had_crlf {
            out.replace("\r\n", "\n").replace('\n', "\r\n")
        } else {
            out
        }
    }

    pub fn accepted_docx_replacements(&self) -> HashMap<(usize, usize), String> {
        let mut map = HashMap::new();
        for item in &self.items {
            if item.decision == ReviewDecision::Accepted {
                if let (Some(key), Some(sug)) = (item.docx_key, item.suggested.as_ref()) {
                    if sug != &item.original {
                        map.insert(key, sug.clone());
                    }
                }
            }
        }
        map
    }

    pub fn stats(&self) -> (usize, usize, usize, usize) {
        let mut reviewed = 0usize;
        let mut accepted = 0usize;
        let mut pending_reviewed = 0usize;
        let mut flagged_pending = 0usize;
        for item in &self.items {
            if item.suggested.is_some() {
                reviewed += 1;
                if item.has_change() {
                    match item.decision {
                        ReviewDecision::Accepted => accepted += 1,
                        ReviewDecision::Pending => {
                            pending_reviewed += 1;
                            if item.length_delta_pct.is_some() {
                                flagged_pending += 1;
                            }
                        }
                        ReviewDecision::Rejected => {}
                    }
                }
            }
        }
        (reviewed, accepted, pending_reviewed, flagged_pending)
    }

    pub fn accept_all_in_batch(&mut self, batch_idx: usize) {
        let Some(batch) = self.batches.get(batch_idx) else {
            return;
        };
        for &idx in &batch.item_indices {
            if self.items[idx].has_change() {
                self.items[idx].decision = ReviewDecision::Accepted;
            }
        }
    }

    pub fn reject_all_in_batch(&mut self, batch_idx: usize) {
        let Some(batch) = self.batches.get(batch_idx) else {
            return;
        };
        for &idx in &batch.item_indices {
            if self.items[idx].has_change() {
                self.items[idx].decision = ReviewDecision::Rejected;
            }
        }
    }

    pub fn has_unsaved_accepted_changes(&self) -> bool {
        self.items
            .iter()
            .any(|it| it.decision == ReviewDecision::Accepted && it.has_change())
    }

    pub fn next_flagged_batch(&self, after_batch: usize) -> Option<usize> {
        let total = self.batches.len();
        if total == 0 {
            return None;
        }
        let batch_has_flagged = |b_idx: usize| -> bool {
            self.batches[b_idx].item_indices.iter().any(|&item_idx| {
                let it = &self.items[item_idx];
                it.has_change()
                    && it.decision == ReviewDecision::Pending
                    && it.length_delta_pct.is_some()
            })
        };
        for offset in 1..=total {
            let b_idx = (after_batch + offset) % total;
            if batch_has_flagged(b_idx) {
                return Some(b_idx);
            }
        }
        None
    }

    pub fn apply_manual_edit(&mut self, item_index: usize, new_text: String) {
        let Some(item) = self.items.get_mut(item_index) else {
            return;
        };
        let changed = new_text != item.original;
        item.diff_ops = if changed {
            compute_word_diff(&item.original, &new_text)
        } else {
            Vec::new()
        };
        item.length_delta_pct = if changed {
            length_deviation_pct(&item.original, &new_text)
        } else {
            None
        };
        item.error = None;
        item.decision = if changed {
            ReviewDecision::Accepted
        } else {
            ReviewDecision::Pending
        };
        item.suggested = Some(new_text);
    }

    pub fn build_work_items(
        &self,
        scope: ReviewScope,
        current_batch: usize,
    ) -> (Vec<(usize, usize, String)>, usize) {
        let mut work_items: Vec<(usize, usize, String)> = Vec::new();
        if self.batches.is_empty() {
            return (work_items, 0);
        }
        let total_batches = match scope {
            ReviewScope::OneBatch => {
                let b_idx = current_batch.min(self.batches.len() - 1);
                for &item_idx in &self.batches[b_idx].item_indices {
                    work_items.push((0, item_idx, self.items[item_idx].original.clone()));
                }
                1
            }
            ReviewScope::WholeFile => {
                for (b_idx, batch) in self.batches.iter().enumerate() {
                    for &item_idx in &batch.item_indices {
                        work_items.push((b_idx, item_idx, self.items[item_idx].original.clone()));
                    }
                }
                self.batches.len()
            }
        };
        (work_items, total_batches)
    }

    pub fn apply_review_result(
        &mut self,
        item_index: usize,
        res: Result<String, String>,
        prompt_mode: PromptMode,
        auto_accept_unflagged: bool,
    ) {
        let Some(item) = self.items.get_mut(item_index) else {
            return;
        };
        match res {
            Ok(fixed) => {
                let changed = fixed != item.original;
                item.diff_ops = if changed {
                    compute_word_diff(&item.original, &fixed)
                } else {
                    Vec::new()
                };
                let delta = if changed {
                    length_deviation_pct(&item.original, &fixed)
                } else {
                    None
                };
                item.length_delta_pct = delta;
                item.error = None;
                let sanity_flagged =
                    changed && check_output_sanity(prompt_mode, &item.original, &fixed).is_some();
                item.decision =
                    if changed && auto_accept_unflagged && delta.is_none() && !sanity_flagged {
                        ReviewDecision::Accepted
                    } else {
                        ReviewDecision::Pending
                    };
                item.suggested = Some(fixed);
            }
            Err(err_msg) => {
                item.error = Some(err_msg);
                item.suggested = None;
                item.diff_ops.clear();
                item.length_delta_pct = None;
                item.decision = ReviewDecision::Pending;
            }
        }
    }
}

fn word_count(s: &str) -> usize {
    s.split_whitespace().count()
}

fn build_batches(items: &[ReviewItem]) -> Vec<ReviewBatch> {
    let mut batches: Vec<ReviewBatch> = Vec::new();
    let mut cur_indices: Vec<usize> = Vec::new();
    let mut cur_words = 0usize;

    for (idx, item) in items.iter().enumerate() {
        let wc = word_count(&item.original).max(1);
        if !cur_indices.is_empty()
            && (cur_words + wc > MAX_BATCH_WORDS || cur_words >= TARGET_BATCH_WORDS)
        {
            batches.push(ReviewBatch {
                item_indices: std::mem::take(&mut cur_indices),
                word_count: cur_words,
            });
            cur_words = 0;
        }
        cur_indices.push(idx);
        cur_words += wc;
    }

    if !cur_indices.is_empty() {
        batches.push(ReviewBatch {
            item_indices: cur_indices,
            word_count: cur_words,
        });
    }

    batches
}

fn split_lines_keep_newline(s: &str) -> Vec<&str> {
    if s.is_empty() {
        return Vec::new();
    }
    let mut lines = Vec::new();
    let mut start = 0usize;
    for (idx, b) in s.bytes().enumerate() {
        if b == b'\n' {
            lines.push(&s[start..=idx]);
            start = idx + 1;
        }
    }
    if start < s.len() {
        lines.push(&s[start..]);
    }
    lines
}

fn push_editable_paragraph(
    para_buf: &mut String,
    pieces: &mut Vec<TextPiece>,
    items: &mut Vec<ReviewItem>,
) {
    if para_buf.is_empty() {
        return;
    }
    let raw = std::mem::take(para_buf);
    let trailing_nl = if raw.ends_with('\n') { "\n" } else { "" };
    let body = &raw[..raw.len() - trailing_nl.len()];

    if body.trim().is_empty() {
        pieces.push(TextPiece::Passthrough(raw));
        return;
    }

    let id = items.len();
    items.push(ReviewItem {
        id,
        docx_key: None,
        original: body.to_string(),
        suggested: None,
        diff_ops: Vec::new(),
        decision: ReviewDecision::Pending,
        length_delta_pct: None,
        error: None,
    });
    pieces.push(TextPiece::Editable(id));
    if !trailing_nl.is_empty() {
        pieces.push(TextPiece::Passthrough(trailing_nl.to_string()));
    }
}

pub fn parse_txt_pieces(content_lf: &str) -> (Vec<TextPiece>, Vec<ReviewItem>) {
    let mut pieces = Vec::new();
    let mut items = Vec::new();
    let mut para_buf = String::new();

    for line in split_lines_keep_newline(content_lf) {
        if line.trim().is_empty() {
            push_editable_paragraph(&mut para_buf, &mut pieces, &mut items);
            pieces.push(TextPiece::Passthrough(line.to_string()));
        } else {
            para_buf.push_str(line);
        }
    }
    push_editable_paragraph(&mut para_buf, &mut pieces, &mut items);
    (pieces, items)
}

fn detect_fence_open(line: &str) -> Option<(char, usize)> {
    let stripped = line.trim_start_matches(' ');
    let leading_spaces = line.len() - stripped.len();
    if leading_spaces > 3 {
        return None;
    }
    let first = stripped.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = stripped.chars().take_while(|&c| c == first).count();
    if count >= 3 && (first != '`' || !stripped[count..].contains('`')) {
        Some((first, count))
    } else {
        None
    }
}

fn is_fence_close(line: &str, ch: char, min_len: usize) -> bool {
    let stripped = line.trim_start_matches(' ');
    let leading_spaces = line.len() - stripped.len();
    if leading_spaces > 3 {
        return false;
    }
    let count = stripped.chars().take_while(|&c| c == ch).count();
    count >= min_len && stripped[count..].trim().is_empty()
}

fn is_markdown_thematic_break(trimmed: &str) -> bool {
    let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.len() < 3 {
        return false;
    }
    let first = compact.chars().next().unwrap_or(' ');
    matches!(first, '-' | '*' | '_') && compact.chars().all(|c| c == first)
}

fn is_markdown_list_item(trimmed: &str) -> bool {
    if trimmed.starts_with("- ") || trimmed.starts_with("* ") || trimmed.starts_with("+ ") {
        return true;
    }
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0 && digits < trimmed.len() {
        let rest = &trimmed[digits..];
        return rest.starts_with(". ") || rest.starts_with(") ");
    }
    false
}

pub fn parse_markdown_pieces(content_lf: &str) -> (Vec<TextPiece>, Vec<ReviewItem>) {
    let lines = split_lines_keep_newline(content_lf);
    let mut pieces = Vec::new();
    let mut items = Vec::new();
    let mut para_buf = String::new();
    let mut i = 0usize;

    // Preserve YAML frontmatter verbatim if present at start of file.
    if lines.first().is_some_and(|l| l.trim() == "---") {
        let mut end_idx = None;
        for (j, line) in lines.iter().enumerate().skip(1) {
            let t = line.trim();
            if t == "---" || t == "..." {
                end_idx = Some(j);
                break;
            }
        }
        if let Some(end) = end_idx {
            let mut fm = String::new();
            for line in &lines[..=end] {
                fm.push_str(line);
            }
            pieces.push(TextPiece::Passthrough(fm));
            i = end + 1;
        }
    }

    let mut active_fence: Option<(char, usize)> = None;
    let mut fence_buf = String::new();

    while i < lines.len() {
        let line = lines[i];
        i += 1;

        if let Some((fch, flen)) = active_fence {
            fence_buf.push_str(line);
            if is_fence_close(line, fch, flen) {
                pieces.push(TextPiece::Passthrough(std::mem::take(&mut fence_buf)));
                active_fence = None;
            }
            continue;
        }

        if let Some((fch, flen)) = detect_fence_open(line) {
            push_editable_paragraph(&mut para_buf, &mut pieces, &mut items);
            active_fence = Some((fch, flen));
            fence_buf.push_str(line);
            continue;
        }

        let trimmed = line.trim();
        if trimmed.is_empty()
            || is_markdown_thematic_break(trimmed)
            || (trimmed.starts_with("![") && trimmed.ends_with(')'))
            || (trimmed.starts_with("<!--") && trimmed.ends_with("-->"))
        {
            push_editable_paragraph(&mut para_buf, &mut pieces, &mut items);
            pieces.push(TextPiece::Passthrough(line.to_string()));
        } else if trimmed.starts_with('#') {
            push_editable_paragraph(&mut para_buf, &mut pieces, &mut items);
            para_buf.push_str(line);
            push_editable_paragraph(&mut para_buf, &mut pieces, &mut items);
        } else if is_markdown_list_item(trimmed) {
            push_editable_paragraph(&mut para_buf, &mut pieces, &mut items);
            para_buf.push_str(line);
        } else {
            para_buf.push_str(line);
        }
    }

    if !fence_buf.is_empty() {
        pieces.push(TextPiece::Passthrough(fence_buf));
    }
    push_editable_paragraph(&mut para_buf, &mut pieces, &mut items);
    (pieces, items)
}

fn tokenize_diff(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut iter = s.char_indices().peekable();
    while let Some((start, ch)) = iter.next() {
        if ch.is_whitespace() {
            let mut end = start + ch.len_utf8();
            while let Some(&(next_i, next_c)) = iter.peek() {
                if next_c.is_whitespace() {
                    end = next_i + next_c.len_utf8();
                    iter.next();
                } else {
                    break;
                }
            }
            out.push(&s[start..end]);
        } else if ch.is_alphanumeric() || ch == '\'' || ch == '-' {
            let mut end = start + ch.len_utf8();
            while let Some(&(next_i, next_c)) = iter.peek() {
                if next_c.is_alphanumeric() || next_c == '\'' || next_c == '-' {
                    end = next_i + next_c.len_utf8();
                    iter.next();
                } else {
                    break;
                }
            }
            out.push(&s[start..end]);
        } else {
            out.push(&s[start..start + ch.len_utf8()]);
        }
    }
    out
}

fn push_diff_op(ops: &mut Vec<DiffOp>, next: DiffOp) {
    match (ops.last_mut(), next) {
        (Some(DiffOp::Equal(prev)), DiffOp::Equal(s)) => prev.push_str(&s),
        (Some(DiffOp::Delete(prev)), DiffOp::Delete(s)) => prev.push_str(&s),
        (Some(DiffOp::Insert(prev)), DiffOp::Insert(s)) => prev.push_str(&s),
        (_, op) => ops.push(op),
    }
}

/// Collects clean, deduplicated words from deleted diff spans for 1-click Ignore Words chips.
pub fn extract_ignorable_original_words(ops: &[DiffOp]) -> Vec<String> {
    const TRIM_CHARS: &[char] = &[
        '.', ',', '!', '?', ';', ':', '\'', '"', '(', ')', '[', ']', '{', '}', '<', '>', '“',
        '”', '‘', '’',
    ];
    let mut out: Vec<String> = Vec::new();
    for op in ops {
        let DiffOp::Delete(span) = op else {
            continue;
        };
        for raw in span.split_whitespace() {
            let cleaned = raw.trim_matches(TRIM_CHARS);
            let alnum_count = cleaned.chars().filter(|c| c.is_alphanumeric()).count();
            if alnum_count < 2 {
                continue;
            }
            if !out
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(cleaned))
            {
                out.push(cleaned.to_string());
                if out.len() >= 8 {
                    return out;
                }
            }
        }
    }
    out
}

pub fn compute_word_diff(old: &str, new: &str) -> Vec<DiffOp> {
    if old == new {
        return if old.is_empty() {
            Vec::new()
        } else {
            vec![DiffOp::Equal(old.to_string())]
        };
    }

    let a = tokenize_diff(old);
    let b = tokenize_diff(new);

    let mut prefix = 0usize;
    while prefix < a.len() && prefix < b.len() && a[prefix] == b[prefix] {
        prefix += 1;
    }

    let mut suffix = 0usize;
    while suffix < (a.len() - prefix)
        && suffix < (b.len() - prefix)
        && a[a.len() - 1 - suffix] == b[b.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let mid_a = &a[prefix..a.len() - suffix];
    let mid_b = &b[prefix..b.len() - suffix];

    let mut ops = Vec::new();
    for &tok in &a[..prefix] {
        push_diff_op(&mut ops, DiffOp::Equal(tok.to_string()));
    }

    let m = mid_a.len();
    let n = mid_b.len();
    if m == 0 {
        for &tok in mid_b {
            push_diff_op(&mut ops, DiffOp::Insert(tok.to_string()));
        }
    } else if n == 0 {
        for &tok in mid_a {
            push_diff_op(&mut ops, DiffOp::Delete(tok.to_string()));
        }
    } else if m.saturating_mul(n) > 250_000 {
        for &tok in mid_a {
            push_diff_op(&mut ops, DiffOp::Delete(tok.to_string()));
        }
        for &tok in mid_b {
            push_diff_op(&mut ops, DiffOp::Insert(tok.to_string()));
        }
    } else {
        let cols = n + 1;
        let mut dp = vec![0u32; (m + 1) * cols];
        for i in (0..m).rev() {
            for j in (0..n).rev() {
                dp[i * cols + j] = if mid_a[i] == mid_b[j] {
                    dp[(i + 1) * cols + (j + 1)] + 1
                } else {
                    dp[(i + 1) * cols + j].max(dp[i * cols + (j + 1)])
                };
            }
        }
        let mut i = 0usize;
        let mut j = 0usize;
        while i < m && j < n {
            if mid_a[i] == mid_b[j] {
                push_diff_op(&mut ops, DiffOp::Equal(mid_a[i].to_string()));
                i += 1;
                j += 1;
            } else if dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)] {
                push_diff_op(&mut ops, DiffOp::Delete(mid_a[i].to_string()));
                i += 1;
            } else {
                push_diff_op(&mut ops, DiffOp::Insert(mid_b[j].to_string()));
                j += 1;
            }
        }
        while i < m {
            push_diff_op(&mut ops, DiffOp::Delete(mid_a[i].to_string()));
            i += 1;
        }
        while j < n {
            push_diff_op(&mut ops, DiffOp::Insert(mid_b[j].to_string()));
            j += 1;
        }
    }

    for &tok in &a[a.len() - suffix..] {
        push_diff_op(&mut ops, DiffOp::Equal(tok.to_string()));
    }

    ops
}

pub fn length_deviation_pct(original: &str, suggested: &str) -> Option<f32> {
    let orig_len = original.chars().count();
    if orig_len < 12 {
        return None;
    }
    let new_len = suggested.chars().count();
    let pct = ((new_len as f32 - orig_len as f32) / (orig_len as f32)) * 100.0;
    if pct.abs() > 25.0 {
        Some(pct)
    } else {
        None
    }
}

fn write_text_file(tmp_path: &Path, content: &str) -> Result<()> {
    let mut f = File::create(tmp_path)
        .with_context(|| format!("Failed to create temporary file {}", tmp_path.display()))?;
    f.write_all(content.as_bytes())?;
    f.flush()?;
    f.sync_all()?;
    Ok(())
}

fn validate_text_file(tmp_path: &Path) -> Result<()> {
    let text = fs::read_to_string(tmp_path)
        .with_context(|| format!("Temporary file {} is not valid UTF-8", tmp_path.display()))?;
    if text.is_empty() {
        bail!("Temporary output file is empty");
    }
    Ok(())
}

pub fn save_document(doc: &LoadedDocument, backup_dir: &Path, keep_last: usize) -> Result<PathBuf> {
    match doc.format {
        DocFormat::Txt | DocFormat::Markdown => {
            let content = doc.render_text_output();
            atomic_save_with_backup(
                &doc.path,
                backup_dir,
                keep_last,
                |tmp| write_text_file(tmp, &content),
                validate_text_file,
            )
        }
        DocFormat::Docx => {
            let docx_ref = doc
                .docx
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("Missing DOCX structure in loaded document"))?;
            let replacements = doc.accepted_docx_replacements();
            atomic_save_with_backup(
                &doc.path,
                backup_dir,
                keep_last,
                |tmp| write_patched_docx(&doc.path, tmp, docx_ref, &replacements),
                validate_docx,
            )
        }
    }
}

pub fn save_document_as(doc: &LoadedDocument, dest: &Path) -> Result<()> {
    let dest_fmt = DocFormat::from_path(dest).map_err(|_| {
        anyhow::anyhow!(
            "Save As destination must keep the .{} extension",
            doc.format.default_extension()
        )
    })?;
    if dest_fmt != doc.format {
        bail!(
            "Cannot save a {} document as .{} — please use a .{} extension",
            doc.format.label(),
            dest_fmt.default_extension(),
            doc.format.default_extension()
        );
    }

    match doc.format {
        DocFormat::Txt | DocFormat::Markdown => {
            let content = doc.render_text_output();
            atomic_save_new_file(
                dest,
                |tmp| write_text_file(tmp, &content),
                validate_text_file,
            )
        }
        DocFormat::Docx => {
            let docx_ref = doc
                .docx
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("Missing DOCX structure in loaded document"))?;
            let replacements = doc.accepted_docx_replacements();
            atomic_save_new_file(
                dest,
                |tmp| write_patched_docx(&doc.path, tmp, docx_ref, &replacements),
                validate_docx,
            )
        }
    }
}

#[derive(Debug)]
pub enum DocWorkerEvent {
    Progress {
        batch_index: usize,
        total_batches: usize,
        completed_items: usize,
        total_items: usize,
    },
    ItemDone {
        item_index: usize,
        res: Result<String, String>,
        auto_accept_unflagged: bool,
    },
    Finished {
        cancelled: bool,
    },
}

struct BusyResetGuard<N: Fn()> {
    flag: Arc<AtomicBool>,
    on_notify: N,
}

impl<N: Fn()> Drop for BusyResetGuard<N> {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Relaxed);
        (self.on_notify)();
    }
}

#[allow(clippy::too_many_arguments)]
pub fn run_review_loop<F, N>(
    fixer: &F,
    work_items: Vec<(usize, usize, String)>,
    total_batches: usize,
    mode: PromptMode,
    preserve_markdown: bool,
    auto_accept_unflagged: bool,
    cancel: Arc<AtomicBool>,
    doc_review_busy: Arc<AtomicBool>,
    event_tx: Sender<DocWorkerEvent>,
    on_notify: N,
) where
    F: TextFixer + ?Sized,
    N: Fn(),
{
    doc_review_busy.store(true, Ordering::Relaxed);
    let guard = BusyResetGuard {
        flag: doc_review_busy,
        on_notify,
    };
    let total_items = work_items.len();
    let mut cancelled = false;

    for (done_idx, (batch_index, item_index, original)) in work_items.into_iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            cancelled = true;
            break;
        }

        let _ = event_tx.send(DocWorkerEvent::Progress {
            batch_index,
            total_batches,
            completed_items: done_idx,
            total_items,
        });
        (guard.on_notify)();

        let res = if original.trim().is_empty() {
            Ok(original)
        } else {
            match fixer.fix_text_with_options(
                original,
                mode,
                preserve_markdown,
                Some(Arc::clone(&cancel)),
            ) {
                Ok((fixed, _ms)) => Ok(fixed),
                Err(err) => {
                    let msg = err.to_string();
                    if cancel.load(Ordering::Relaxed) || msg.contains("cancelled") {
                        cancelled = true;
                        break;
                    }
                    Err(msg)
                }
            }
        };

        if cancel.load(Ordering::Relaxed) {
            cancelled = true;
            break;
        }

        let _ = event_tx.send(DocWorkerEvent::ItemDone {
            item_index,
            res,
            auto_accept_unflagged,
        });
        let _ = event_tx.send(DocWorkerEvent::Progress {
            batch_index,
            total_batches,
            completed_items: done_idx + 1,
            total_items,
        });
        (guard.on_notify)();
    }

    let _ = event_tx.send(DocWorkerEvent::Finished { cancelled });
    (guard.on_notify)();
}

#[allow(clippy::too_many_arguments)]
pub fn spawn_review_worker_with_fixer<F, N>(
    fixer: Arc<F>,
    work_items: Vec<(usize, usize, String)>,
    total_batches: usize,
    mode: PromptMode,
    preserve_markdown: bool,
    auto_accept_unflagged: bool,
    cancel: Arc<AtomicBool>,
    doc_review_busy: Arc<AtomicBool>,
    event_tx: Sender<DocWorkerEvent>,
    on_notify: N,
) -> Result<JoinHandle<()>>
where
    F: TextFixer + ?Sized + 'static,
    N: Fn() + Send + 'static,
{
    doc_review_busy.store(true, Ordering::Relaxed);
    let busy_for_err = Arc::clone(&doc_review_busy);
    thread::Builder::new()
        .name("doc-review-worker".to_string())
        .spawn(move || {
            run_review_loop(
                fixer.as_ref(),
                work_items,
                total_batches,
                mode,
                preserve_markdown,
                auto_accept_unflagged,
                cancel,
                doc_review_busy,
                event_tx,
                on_notify,
            );
        })
        .inspect_err(|_| {
            busy_for_err.store(false, Ordering::Relaxed);
        })
        .context("Failed to spawn document review worker thread")
}

#[allow(clippy::too_many_arguments)]
pub fn spawn_review_worker(
    llm: Arc<LlmHandle>,
    work_items: Vec<(usize, usize, String)>,
    total_batches: usize,
    mode: PromptMode,
    preserve_markdown: bool,
    auto_accept_unflagged: bool,
    cancel: Arc<AtomicBool>,
    doc_review_busy: Arc<AtomicBool>,
    event_tx: Sender<DocWorkerEvent>,
    ctx: egui::Context,
) -> Result<JoinHandle<()>> {
    spawn_review_worker_with_fixer(
        llm,
        work_items,
        total_batches,
        mode,
        preserve_markdown,
        auto_accept_unflagged,
        cancel,
        doc_review_busy,
        event_tx,
        move || ctx.request_repaint(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn txt_chunking_preserves_crlf_and_respects_accept_reject() {
        let raw = "First pargraph with typo.\r\n\r\nSecond pargraph stays.\r\n";
        let (pieces, mut items) = parse_txt_pieces(&raw.replace("\r\n", "\n"));
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].original, "First pargraph with typo.");
        assert_eq!(items[1].original, "Second pargraph stays.");

        items[0].suggested = Some("First paragraph with typo.".to_string());
        items[0].decision = ReviewDecision::Accepted;
        items[1].suggested = Some("Second paragraph changed.".to_string());
        items[1].decision = ReviewDecision::Rejected;

        let batches = build_batches(&items);
        let doc = LoadedDocument {
            path: PathBuf::from("test.txt"),
            format: DocFormat::Txt,
            pieces,
            docx: None,
            items,
            batches,
            had_crlf: true,
        };
        assert_eq!(
            doc.render_text_output(),
            "First paragraph with typo.\r\n\r\nSecond pargraph stays.\r\n"
        );
    }

    #[test]
    fn markdown_chunking_preserves_frontmatter_and_fenced_code_blocks() {
        let md = "---\ntitle: My Doc\n---\n\n# Headingg\n\nIntro txt here.\n\n```rust\nlet wrd = \"dont touch\";\n```\n\nClosingg line.\n";
        let (pieces, mut items) = parse_markdown_pieces(md);
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].original, "# Headingg");
        assert_eq!(items[1].original, "Intro txt here.");
        assert_eq!(items[2].original, "Closingg line.");

        items[0].suggested = Some("# Heading".to_string());
        items[0].decision = ReviewDecision::Accepted;
        items[2].suggested = Some("Closing line.".to_string());
        items[2].decision = ReviewDecision::Accepted;

        let batches = build_batches(&items);
        let doc = LoadedDocument {
            path: PathBuf::from("notes.md"),
            format: DocFormat::Markdown,
            pieces,
            docx: None,
            items,
            batches,
            had_crlf: false,
        };
        let rendered = doc.render_text_output();
        assert!(rendered.starts_with("---\ntitle: My Doc\n---\n\n# Heading\n"));
        assert!(rendered.contains("```rust\nlet wrd = \"dont touch\";\n```"));
        assert!(rendered.ends_with("Closing line.\n"));
    }

    #[test]
    fn word_diff_identifies_replacements_and_insertions() {
        let old = "The qucik brown fox";
        let new = "The quick brown red fox";
        let ops = compute_word_diff(old, new);
        assert_eq!(
            ops,
            vec![
                DiffOp::Equal("The ".to_string()),
                DiffOp::Delete("qucik".to_string()),
                DiffOp::Insert("quick".to_string()),
                DiffOp::Equal(" brown".to_string()),
                DiffOp::Insert(" red".to_string()),
                DiffOp::Equal(" fox".to_string()),
            ]
        );
        let reconstructed_old: String = ops
            .iter()
            .filter_map(|op| match op {
                DiffOp::Equal(s) | DiffOp::Delete(s) => Some(s.as_str()),
                DiffOp::Insert(_) => None,
            })
            .collect();
        let reconstructed_new: String = ops
            .iter()
            .filter_map(|op| match op {
                DiffOp::Equal(s) | DiffOp::Insert(s) => Some(s.as_str()),
                DiffOp::Delete(_) => None,
            })
            .collect();
        assert_eq!(reconstructed_old, old);
        assert_eq!(reconstructed_new, new);
    }

    #[test]
    fn length_deviation_flags_over_25_percent_only() {
        assert!(length_deviation_pct("short", "much longer text").is_none());
        assert!(length_deviation_pct("This is a normal sentence.", "This is a normal sentence!").is_none());
        let flagged_short = length_deviation_pct(
            "This is a moderately long sentence with several words.",
            "Too short.",
        );
        assert!(flagged_short.is_some_and(|p| p < -25.0));
        let flagged_long = length_deviation_pct(
            "This is a normal sentence.",
            "This is a much much much longer rewritten sentence with lots of extra words added.",
        );
        assert!(flagged_long.is_some_and(|p| p > 25.0));
    }

    #[test]
    fn rejects_unsupported_pdf_extension() {
        assert!(DocFormat::from_path(Path::new("report.pdf")).is_err());
        assert_eq!(DocFormat::from_path(Path::new("a.txt")).unwrap(), DocFormat::Txt);
        assert_eq!(DocFormat::from_path(Path::new("a.md")).unwrap(), DocFormat::Markdown);
        assert_eq!(DocFormat::from_path(Path::new("a.docx")).unwrap(), DocFormat::Docx);
    }

    #[test]
    fn save_document_as_rejects_mismatched_extension() {
        let dir = std::env::temp_dir().join(format!("kbllm_save_as_ext_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let (pieces, items) = parse_txt_pieces("Hello world.\n");
        let batches = build_batches(&items);
        let doc = LoadedDocument {
            path: dir.join("input.txt"),
            format: DocFormat::Txt,
            pieces,
            docx: None,
            items,
            batches,
            had_crlf: false,
        };
        let mismatched = dir.join("output.docx");
        assert!(save_document_as(&doc, &mismatched).is_err());
        assert!(!mismatched.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unchanged_suggestions_are_not_counted_or_batch_accepted() {
        let (pieces, mut items) = parse_txt_pieces("Clean sentence.\n\nBad speling.\n");
        items[0].suggested = Some("Clean sentence.".to_string());
        items[1].suggested = Some("Bad spelling.".to_string());
        let batches = build_batches(&items);
        let mut doc = LoadedDocument {
            path: PathBuf::from("test.txt"),
            format: DocFormat::Txt,
            pieces,
            docx: None,
            items,
            batches,
            had_crlf: false,
        };

        assert_eq!(doc.stats(), (2, 0, 1, 0));
        doc.accept_all_in_batch(0);
        assert_eq!(doc.stats(), (2, 1, 0, 0));
        assert_eq!(doc.items[0].decision, ReviewDecision::Pending);
        assert_eq!(doc.items[1].decision, ReviewDecision::Accepted);
    }

    #[test]
    fn markdown_inline_triple_backtick_span_at_line_start_does_not_open_fence() {
        let md = "``` `foo` ``` is an inline example.\n\nThis secnd paragraph must still be reviewed.\n";
        let (_pieces, items) = parse_markdown_pieces(md);
        assert_eq!(items.len(), 2);
        assert!(items[1].original.contains("secnd paragraph"));
    }

    use std::io::Read;
    use std::sync::atomic::AtomicU64;
    use std::sync::{mpsc, Mutex};
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipArchive, ZipWriter};

    static DOC_TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_doc_dir(name: &str) -> PathBuf {
        let seq = DOC_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "kbllm_doc_review_{name}_{}_{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    type FixCallLog = Vec<(String, PromptMode, bool)>;
    type MockFixHandler = Box<dyn Fn(&str, PromptMode, bool, &AtomicBool) -> Result<String> + Send + Sync>;

    struct MockFixer {
        calls: Mutex<FixCallLog>,
        handler: MockFixHandler,
    }

    impl MockFixer {
        fn new<F>(handler: F) -> Self
        where
            F: Fn(&str, PromptMode, bool, &AtomicBool) -> Result<String> + Send + Sync + 'static,
        {
            Self {
                calls: Mutex::new(Vec::new()),
                handler: Box::new(handler),
            }
        }
    }

    impl TextFixer for MockFixer {
        fn fix_text_with_options(
            &self,
            text: String,
            mode: PromptMode,
            preserve_markdown: bool,
            cancel: Option<Arc<AtomicBool>>,
        ) -> Result<(String, u128)> {
            self.calls
                .lock()
                .unwrap()
                .push((text.clone(), mode, preserve_markdown));
            let dummy_cancel = AtomicBool::new(false);
            let flag = cancel.as_deref().unwrap_or(&dummy_cancel);
            let out = (self.handler)(&text, mode, preserve_markdown, flag)?;
            Ok((out, 1))
        }
    }

    fn make_words_item(id: usize, count: usize) -> ReviewItem {
        let original = (0..count)
            .map(|i| format!("w{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        ReviewItem {
            id,
            docx_key: None,
            original,
            suggested: None,
            diff_ops: Vec::new(),
            decision: ReviewDecision::Pending,
            length_delta_pct: None,
            error: None,
        }
    }

    fn build_multipage_docx(path: &Path, para_count: usize, words_per_para: usize) {
        let mut body = String::new();
        for p in 0..para_count {
            let words = (0..words_per_para)
                .map(|w| format!("w{p}_{w}"))
                .collect::<Vec<_>>()
                .join(" ");
            if p == 1 {
                body.push_str(&format!(
                    "<w:p><w:r><w:rPr><w:b/></w:rPr><w:t xml:space=\"preserve\">Helo </w:t></w:r><w:r><w:t>{words}</w:t></w:r></w:p>"
                ));
            } else {
                body.push_str(&format!("<w:p><w:r><w:t>Typo {words}</w:t></w:r></w:p>"));
            }
            if p == 4 || p == 9 {
                body.push_str(r#"<w:p><w:r><w:br w:type="page"/></w:r></w:p>"#);
            }
        }
        body.push_str("<w:tbl><w:tr><w:tc><w:p><w:r><w:t>Tabel cell</w:t></w:r></w:p></w:tc></w:tr></w:tbl>");

        let doc_xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
            <w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\">\
            <w:body>{body}</w:body></w:document>"
        );

        let file = File::create(path).unwrap();
        let mut zw = ZipWriter::new(file);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        zw.start_file("[Content_Types].xml", opts).unwrap();
        zw.write_all(b"<Types/>").unwrap();
        zw.start_file("word/styles.xml", opts).unwrap();
        zw.write_all(b"<w:styles>keep</w:styles>").unwrap();
        zw.start_file("word/media/pic.png", opts).unwrap();
        zw.write_all(&[0x89, b'P', b'N', b'G']).unwrap();
        zw.start_file("word/document.xml", opts).unwrap();
        zw.write_all(doc_xml.as_bytes()).unwrap();
        zw.finish().unwrap();
    }

    #[test]
    fn txt_and_md_edge_cases_empty_invalid_utf8_crlf_and_pdf_rejection() {
        let dir = temp_doc_dir("edge_docs");
        let backup_dir = dir.join("Backups");

        // Empty and whitespace-only .txt files.
        let empty_txt = dir.join("empty.txt");
        fs::write(&empty_txt, "").unwrap();
        let doc_empty = LoadedDocument::load(empty_txt.clone()).unwrap();
        assert!(doc_empty.items.is_empty());
        assert!(doc_empty.batches.is_empty());
        assert_eq!(doc_empty.render_text_output(), "");
        assert!(save_document(&doc_empty, &backup_dir, 5).is_err());

        let ws_txt = dir.join("ws.txt");
        fs::write(&ws_txt, "   \r\n\t\r\n").unwrap();
        let doc_ws = LoadedDocument::load(ws_txt).unwrap();
        assert!(doc_ws.items.is_empty());
        assert!(doc_ws.batches.is_empty());
        assert_eq!(doc_ws.render_text_output(), "   \r\n\t\r\n");

        // Invalid UTF-8 in .txt and .md fails cleanly.
        let bad_txt = dir.join("bad.txt");
        fs::write(&bad_txt, [0xFF, 0xFE, 0x00]).unwrap();
        assert!(LoadedDocument::load(bad_txt).is_err());
        let bad_md = dir.join("bad.md");
        fs::write(&bad_md, [0x80, 0x81]).unwrap();
        assert!(LoadedDocument::load(bad_md).is_err());

        // Existing .pdf on disk is rejected cleanly; save_document_as to .pdf does not create file.
        let pdf_path = dir.join("document.pdf");
        fs::write(&pdf_path, b"%PDF-1.4\n%EOF\n").unwrap();
        let pdf_err = LoadedDocument::load(pdf_path.clone()).unwrap_err();
        assert!(pdf_err.to_string().contains("Unsupported file type"));
        assert!(DocFormat::from_path(Path::new("REPORT.PDF")).is_err());

        // CRLF suggestion containing \r\n must not turn into \r\r\n.
        let crlf_txt = dir.join("crlf.txt");
        fs::write(&crlf_txt, "line1\r\nline2\r\n").unwrap();
        let mut doc_crlf = LoadedDocument::load(crlf_txt).unwrap();
        doc_crlf.items[0].suggested = Some("Line 1\r\nLine 2".to_string());
        doc_crlf.items[0].decision = ReviewDecision::Accepted;
        assert_eq!(doc_crlf.render_text_output(), "Line 1\r\nLine 2\r\n");
        let pdf_out = dir.join("out.pdf");
        assert!(save_document_as(&doc_crlf, &pdf_out).is_err());
        assert!(!pdf_out.exists());

        // Markdown edge cases: '...' frontmatter, ~~~ fence, unclosed fence at EOF, breaks, images, comments, lists.
        let md_path = dir.join("complex.md");
        let md_content = concat!(
            "---\ntitle: Edge\n...\n\n",
            "***\n\n",
            "![alt](img.png)\n\n",
            "<!-- comment -->\n\n",
            "- first itm\n",
            "2) second itm\n\n",
            "~~~\ncode_typo()\n~~~\n\n",
            "## Hedading\n\n",
            "```rust\nunclosed_fence_at_eof()\n",
        );
        fs::write(&md_path, md_content).unwrap();
        let mut doc_md = LoadedDocument::load(md_path).unwrap();
        assert_eq!(doc_md.items.len(), 3);
        assert_eq!(doc_md.items[0].original, "- first itm");
        assert_eq!(doc_md.items[1].original, "2) second itm");
        assert_eq!(doc_md.items[2].original, "## Hedading");
        doc_md.items[0].suggested = Some("- first item".to_string());
        doc_md.items[0].decision = ReviewDecision::Accepted;
        doc_md.items[2].suggested = Some("## Heading".to_string());
        doc_md.items[2].decision = ReviewDecision::Accepted;
        let rendered_md = doc_md.render_text_output();
        assert!(rendered_md.starts_with("---\ntitle: Edge\n...\n\n***\n\n![alt](img.png)\n\n<!-- comment -->\n\n"));
        assert!(rendered_md.contains("- first item\n2) second itm\n\n~~~\ncode_typo()\n~~~\n\n## Heading\n\n```rust\nunclosed_fence_at_eof()\n"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn batch_chunking_boundaries_preserve_order_and_work_items() {
        assert!(build_batches(&[]).is_empty());

        // 259 + 91 = 350 <= MAX_BATCH_WORDS (350) and 259 < TARGET_BATCH_WORDS (260) -> 1 batch.
        let items_350 = vec![make_words_item(0, 259), make_words_item(1, 91)];
        let b_350 = build_batches(&items_350);
        assert_eq!(b_350.len(), 1);
        assert_eq!(b_350[0].item_indices, vec![0, 1]);
        assert_eq!(b_350[0].word_count, 350);

        // 259 + 92 = 351 > 350 -> splits into 2 batches.
        let items_351 = vec![make_words_item(0, 259), make_words_item(1, 92)];
        let b_351 = build_batches(&items_351);
        assert_eq!(b_351.len(), 2);
        assert_eq!(b_351[0].item_indices, vec![0]);
        assert_eq!(b_351[1].item_indices, vec![1]);

        // 260 >= TARGET_BATCH_WORDS -> next item starts new batch even if total < 350.
        let items_target = vec![make_words_item(0, 260), make_words_item(1, 1)];
        let b_target = build_batches(&items_target);
        assert_eq!(b_target.len(), 2);

        // Single oversized paragraph (500 words) + trailing small item.
        let items_big = vec![make_words_item(0, 500), make_words_item(1, 5)];
        let b_big = build_batches(&items_big);
        assert_eq!(b_big.len(), 2);
        assert_eq!(b_big[0].word_count, 500);
        assert_eq!(b_big[1].word_count, 5);

        // build_work_items for OneBatch (including clamped index) vs WholeFile.
        let doc = LoadedDocument {
            path: PathBuf::from("b.txt"),
            format: DocFormat::Txt,
            pieces: Vec::new(),
            docx: None,
            items: items_351,
            batches: b_351,
            had_crlf: false,
        };
        let (one_items, one_total) = doc.build_work_items(ReviewScope::OneBatch, 99);
        assert_eq!(one_total, 1);
        assert_eq!(one_items.len(), 1);
        assert_eq!(one_items[0].0, 0);
        assert_eq!(one_items[0].1, 1);

        let (all_items, all_total) = doc.build_work_items(ReviewScope::WholeFile, 0);
        assert_eq!(all_total, 2);
        assert_eq!(
            all_items.iter().map(|x| (x.0, x.1)).collect::<Vec<_>>(),
            vec![(0, 0), (1, 1)]
        );
    }

    #[test]
    fn mock_review_worker_tracks_progress_handles_cancel_panic_errors_and_prompt_routing() {
        let dir = temp_doc_dir("worker_flow");
        let md_path = dir.join("notes.md");
        fs::write(&md_path, "First bad line.\n\nSecond bad line.\n\nThird bad line.\n").unwrap();
        let mut doc = LoadedDocument::load(md_path).unwrap();

        // 1. Happy path + progress sequence + PromptMode & preserve_markdown routing.
        let fixer = Arc::new(MockFixer::new(|text, _mode, _md, _cancel| {
            if text.contains("Second") {
                bail!("LLM request timed out after 5.0s");
            }
            Ok(text.replace("bad", "good"))
        }));
        let (work, total_batches) = doc.build_work_items(ReviewScope::WholeFile, 0);
        let cancel = Arc::new(AtomicBool::new(false));
        let busy = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let notify_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let notify_c = Arc::clone(&notify_count);

        let handle = spawn_review_worker_with_fixer(
            Arc::clone(&fixer),
            work,
            total_batches,
            PromptMode::RewriteClarity,
            true,
            true,
            Arc::clone(&cancel),
            Arc::clone(&busy),
            tx,
            move || {
                notify_c.fetch_add(1, Ordering::Relaxed);
            },
        )
        .unwrap();
        handle.join().unwrap();

        assert!(!busy.load(Ordering::Relaxed));
        assert!(notify_count.load(Ordering::Relaxed) > 0);

        let calls = fixer.calls.lock().unwrap();
        assert_eq!(calls.len(), 3);
        assert!(calls
            .iter()
            .all(|(_, m, md)| *m == PromptMode::RewriteClarity && *md));

        let events: Vec<DocWorkerEvent> = rx.try_iter().collect();
        let progress_steps: Vec<(usize, usize)> = events
            .iter()
            .filter_map(|e| match e {
                DocWorkerEvent::Progress {
                    completed_items,
                    total_items,
                    ..
                } => Some((*completed_items, *total_items)),
                _ => None,
            })
            .collect();
        assert_eq!(
            progress_steps,
            vec![(0, 3), (1, 3), (1, 3), (2, 3), (2, 3), (3, 3)]
        );
        assert!(matches!(
            events.last(),
            Some(DocWorkerEvent::Finished { cancelled: false })
        ));

        for ev in events {
            if let DocWorkerEvent::ItemDone {
                item_index,
                res,
                auto_accept_unflagged,
            } = ev
            {
                doc.apply_review_result(
                    item_index,
                    res,
                    PromptMode::RewriteClarity,
                    auto_accept_unflagged,
                );
            }
        }
        assert_eq!(doc.items[0].decision, ReviewDecision::Accepted);
        assert_eq!(doc.items[0].suggested.as_deref(), Some("First good line."));
        assert_eq!(doc.items[1].decision, ReviewDecision::Pending);
        assert!(doc.items[1]
            .error
            .as_deref()
            .is_some_and(|e| e.contains("timed out")));
        assert_eq!(doc.items[2].decision, ReviewDecision::Accepted);

        // 2. Mid-run cancellation stops subsequent items and clears busy flag.
        let cancel2 = Arc::new(AtomicBool::new(false));
        let cancel2_inner = Arc::clone(&cancel2);
        let cancel_fixer = Arc::new(MockFixer::new(move |text, _, _, _| {
            cancel2_inner.store(true, Ordering::Relaxed);
            Ok(text.to_string())
        }));
        let (tx2, rx2) = mpsc::channel();
        let (work2, tb2) = doc.build_work_items(ReviewScope::WholeFile, 0);
        let h2 = spawn_review_worker_with_fixer(
            Arc::clone(&cancel_fixer),
            work2,
            tb2,
            PromptMode::GrammarAndWrongWords,
            false,
            false,
            cancel2,
            Arc::clone(&busy),
            tx2,
            || {},
        )
        .unwrap();
        h2.join().unwrap();
        assert!(!busy.load(Ordering::Relaxed));
        assert_eq!(cancel_fixer.calls.lock().unwrap().len(), 1);
        let ev2: Vec<DocWorkerEvent> = rx2.try_iter().collect();
        assert!(matches!(
            ev2.last(),
            Some(DocWorkerEvent::Finished { cancelled: true })
        ));

        // 3. Panic inside fixer still resets doc_review_busy via BusyResetGuard.
        let panic_fixer = Arc::new(MockFixer::new(|_, _, _, _| -> Result<String> {
            panic!("simulated worker panic");
        }));
        let (tx3, _rx3) = mpsc::channel();
        let (work3, tb3) = doc.build_work_items(ReviewScope::OneBatch, 0);
        let h3 = spawn_review_worker_with_fixer(
            panic_fixer,
            work3,
            tb3,
            PromptMode::GrammarOnly,
            false,
            false,
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&busy),
            tx3,
            || {},
        )
        .unwrap();
        assert!(h3.join().is_err());
        assert!(!busy.load(Ordering::Relaxed));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_review_result_gates_sanity_and_length_flags_in_whole_file_mode() {
        let (_pieces, items) = parse_txt_pieces(
            "Please fix this sentence now.\n\nPlease read this sentence carefully before sending.\n\nPlease check this sentence carefully.\n\nShort original line here.\n",
        );
        let batches = build_batches(&items);
        let mut doc = LoadedDocument {
            path: PathBuf::from("g.txt"),
            format: DocFormat::Txt,
            pieces: Vec::new(),
            docx: None,
            items,
            batches,
            had_crlf: false,
        };

        // Clean edit -> auto-accepted.
        doc.apply_review_result(0, Ok("Please fix this sentence now!".to_string()), PromptMode::GrammarOnly, true);
        assert_eq!(doc.items[0].decision, ReviewDecision::Accepted);

        // Assistant commentary with <=25% length delta -> must stay Pending (not auto-accepted).
        doc.apply_review_result(
            1,
            Ok("Here is the corrected text: Please read carefully.".to_string()),
            PromptMode::GrammarOnly,
            true,
        );
        assert!(doc.items[1].length_delta_pct.is_none());
        assert_eq!(doc.items[1].decision, ReviewDecision::Pending);

        // Unclosed <think> tag with <=25% length delta -> must stay Pending.
        doc.apply_review_result(
            2,
            Ok("<think>Check this sentence carefully.".to_string()),
            PromptMode::GrammarOnly,
            true,
        );
        assert!(doc.items[2].length_delta_pct.is_none());
        assert_eq!(doc.items[2].decision, ReviewDecision::Pending);

        // >25% length expansion -> flagged and kept Pending.
        doc.apply_review_result(
            3,
            Ok("This short original line here has been expanded way past twenty five percent.".to_string()),
            PromptMode::GrammarOnly,
            true,
        );
        assert_eq!(doc.items[3].decision, ReviewDecision::Pending);
        assert!(doc.items[3].length_delta_pct.is_some_and(|p| p > 25.0));
        assert_eq!(doc.stats().3, 1);
    }

    #[test]
    fn multipage_docx_and_txt_full_roundtrip_with_mock_fixer_and_backup() {
        let dir = temp_doc_dir("full_roundtrip");
        let backup_dir = dir.join("Backups");

        // 1. Multi-batch TXT round-trip.
        let txt_path = dir.join("story.txt");
        let orig_txt = "First pargraph with typo.\r\n\r\nSecond pargraph stays rejected.\r\n";
        fs::write(&txt_path, orig_txt).unwrap();
        let mut txt_doc = LoadedDocument::load(txt_path.clone()).unwrap();
        let txt_fixer = MockFixer::new(|s, _, _, _| Ok(s.replace("pargraph", "paragraph")));
        let (txt_work, txt_tb) = txt_doc.build_work_items(ReviewScope::WholeFile, 0);
        let (tx_t, rx_t) = mpsc::channel();
        run_review_loop(
            &txt_fixer,
            txt_work,
            txt_tb,
            PromptMode::GrammarOnly,
            false,
            true,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            tx_t,
            || {},
        );
        for ev in rx_t.try_iter() {
            if let DocWorkerEvent::ItemDone {
                item_index,
                res,
                auto_accept_unflagged,
            } = ev
            {
                txt_doc.apply_review_result(item_index, res, PromptMode::GrammarOnly, auto_accept_unflagged);
            }
        }
        txt_doc.items[1].decision = ReviewDecision::Rejected;
        let txt_backup = save_document(&txt_doc, &backup_dir, 10).unwrap();
        assert_eq!(fs::read_to_string(&txt_backup).unwrap(), orig_txt);
        assert_eq!(
            fs::read_to_string(&txt_path).unwrap(),
            "First paragraph with typo.\r\n\r\nSecond pargraph stays rejected.\r\n"
        );

        // 2. Multi-page / multi-batch DOCX round-trip (12 paragraphs * 65 words = 780 words -> 3 batches + table cell).
        let docx_path = dir.join("multi.docx");
        build_multipage_docx(&docx_path, 12, 65);
        let orig_docx_bytes = fs::read(&docx_path).unwrap();

        let mut docx_doc = LoadedDocument::load(docx_path.clone()).unwrap();
        assert!(docx_doc.batches.len() >= 3);
        assert_eq!(docx_doc.items.len(), 13);

        let docx_fixer = Arc::new(MockFixer::new(|s, _, _, _| {
            Ok(s.replace("Typo ", "Fixed ")
                .replace("Helo ", "Hello ")
                .replace("Tabel", "Table"))
        }));
        let (docx_work, docx_tb) = docx_doc.build_work_items(ReviewScope::WholeFile, 0);
        let (tx_d, rx_d) = mpsc::channel();
        let h_d = spawn_review_worker_with_fixer(
            Arc::clone(&docx_fixer),
            docx_work,
            docx_tb,
            PromptMode::GrammarOnly,
            false,
            true,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            tx_d,
            || {},
        )
        .unwrap();
        h_d.join().unwrap();
        assert!(docx_fixer
            .calls
            .lock()
            .unwrap()
            .iter()
            .all(|(_, m, md)| *m == PromptMode::GrammarOnly && !*md));

        for ev in rx_d.try_iter() {
            if let DocWorkerEvent::ItemDone {
                item_index,
                res,
                auto_accept_unflagged,
            } = ev
            {
                docx_doc.apply_review_result(item_index, res, PromptMode::GrammarOnly, auto_accept_unflagged);
            }
        }

        let docx_backup = save_document(&docx_doc, &backup_dir, 10).unwrap();
        assert_eq!(fs::read(&docx_backup).unwrap(), orig_docx_bytes);
        validate_docx(&docx_path).unwrap();

        let reloaded = LoadedDocument::load(docx_path.clone()).unwrap();
        assert!(reloaded.items[0].original.starts_with("Fixed "));
        assert!(reloaded.items[1].original.starts_with("Hello "));
        assert_eq!(reloaded.items[12].original, "Table cell");

        let mut archive = ZipArchive::new(File::open(&docx_path).unwrap()).unwrap();
        let mut xml_str = String::new();
        archive
            .by_name("word/document.xml")
            .unwrap()
            .read_to_string(&mut xml_str)
            .unwrap();
        assert!(xml_str.contains(r#"<w:br w:type="page"/>"#));
        assert!(xml_str.contains("<w:rPr><w:b/></w:rPr><w:t xml:space=\"preserve\">Hello </w:t>"));
        assert!(archive.by_name("word/styles.xml").is_ok());
        assert!(archive.by_name("word/media/pic.png").is_ok());

        // 3. Read-only DOCX save_document must fail cleanly without corrupting file.
        let orig_perms = fs::metadata(&docx_path).unwrap().permissions();
        let mut perms = orig_perms.clone();
        perms.set_readonly(true);
        fs::set_permissions(&docx_path, perms).unwrap();
        assert!(save_document(&reloaded, &backup_dir, 10).is_err());
        fs::set_permissions(&docx_path, orig_perms).unwrap();

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_ignorable_original_words_filters_dedups_and_caps() {
        let ops = vec![
            DiffOp::Equal("Talk to ".to_string()),
            DiffOp::Delete("\"ShadowFox,\"".to_string()),
            DiffOp::Insert("Shadow Fox".to_string()),
            DiffOp::Equal(" and ".to_string()),
            DiffOp::Delete("a shadowfox corpa!".to_string()),
            DiffOp::Insert("a ShadowFox Corp".to_string()),
            DiffOp::Delete("w1 w2 w3 w4 w5 w6 w7 w8".to_string()),
        ];
        let words = extract_ignorable_original_words(&ops);
        assert_eq!(
            words,
            vec!["ShadowFox", "corpa", "w1", "w2", "w3", "w4", "w5", "w6"]
        );
    }

    #[test]
    fn review_doc_triage_manual_edit_and_unsaved_helpers_work() {
        let (_pieces, items) = parse_txt_pieces(
            &format!(
                "{}\n\n{}\n\n{}",
                (0..200).map(|i| format!("word{i}")).collect::<Vec<_>>().join(" "),
                "Second short para.",
                &format!(
                    "{} third para.",
                    (0..200).map(|i| format!("term{i}")).collect::<Vec<_>>().join(" ")
                )
            ),
        );
        let batches = build_batches(&items);
        assert!(batches.len() >= 2);
        let mut doc = LoadedDocument {
            path: PathBuf::from("triage.txt"),
            format: DocFormat::Txt,
            pieces: Vec::new(),
            docx: None,
            items,
            batches,
            had_crlf: false,
        };

        assert!(!doc.has_unsaved_accepted_changes());
        doc.apply_review_result(0, Ok(format!("{}!", doc.items[0].original)), PromptMode::GrammarOnly, false);
        assert_eq!(doc.items[0].decision, ReviewDecision::Pending);

        doc.accept_all_in_batch(0);
        assert!(doc.has_unsaved_accepted_changes());
        doc.reject_all_in_batch(0);
        assert!(!doc.has_unsaved_accepted_changes());

        // Flag last item (in later batch) with >25% length expansion.
        let last_idx = doc.items.len() - 1;
        let expanded = format!(
            "{} {}",
            doc.items[last_idx].original, doc.items[last_idx].original
        );
        doc.apply_review_result(
            last_idx,
            Ok(expanded),
            PromptMode::GrammarOnly,
            true,
        );
        let flagged_batch = doc.next_flagged_batch(0);
        assert_eq!(flagged_batch, Some(doc.batches.len() - 1));

        // Manual edit accepts when changed and reverts to Pending when equal to original.
        doc.apply_manual_edit(1, "Second short paragraph.".to_string());
        assert_eq!(doc.items[1].decision, ReviewDecision::Accepted);
        assert!(doc.has_unsaved_accepted_changes());

        let orig1 = doc.items[1].original.clone();
        doc.apply_manual_edit(1, orig1);
        assert_eq!(doc.items[1].decision, ReviewDecision::Pending);
    }
}
