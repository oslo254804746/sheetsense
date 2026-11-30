use std::borrow::Cow;

use sheetsense_core::{
    CellDiff, ColumnDiff, ColumnStatus, CompareOptions, RowDiff, RowKind, StructuredDiff,
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::folding::{
    compute_collision_free_arrow, compute_visible_cols, compute_visible_rows, VisibleItem,
};
use crate::highlighter::classify_meta_header_marker;

const ANSI_RESET: &str = "\x1b[0m";
const ANSI_DIM: &str = "\x1b[2m";
const ANSI_RED: &str = "\x1b[31m";
const ANSI_GREEN: &str = "\x1b[32m";
const ANSI_YELLOW: &str = "\x1b[33m";
const ANSI_CYAN: &str = "\x1b[36m";

/// Configuration options for CJK-aligned ANSI terminal table rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnsiOptions {
    /// Emit ANSI SGR color escape sequences (`true` by default).
    pub color: bool,
    /// Minimum visual column width in terminal cells (`3` by default).
    pub min_col_width: usize,
    /// Maximum visual column width in terminal cells before `'…'` truncation (`48` by default).
    pub max_col_width: usize,
    /// Maximum total visual table width (including borders and padding) before automatically
    /// switching to the compact record/card streaming layout (`180` by default).
    pub max_total_width: usize,
}

impl Default for AnsiOptions {
    fn default() -> Self {
        Self {
            color: true,
            min_col_width: 3,
            max_col_width: 48,
            max_total_width: 180,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CellTone {
    Plain,
    Added,
    Deleted,
    Modified,
    HeaderOrMoved,
    Dim,
}

#[derive(Debug, Clone)]
enum CellContent {
    Single { text: String, tone: CellTone },
    Transition { old: String, new: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowBand {
    Header,
    Data,
}

#[derive(Debug, Clone)]
struct LogicalRow {
    band: RowBand,
    is_elided: bool,
    tag: CellContent,
    cells: Vec<CellContent>,
}

impl CellContent {
    fn plain_text(&self, arrow: &str) -> Cow<'_, str> {
        match self {
            Self::Single { text, .. } => Cow::Borrowed(text.as_str()),
            Self::Transition { old, new } => Cow::Owned(format!("{old}{arrow}{new}")),
        }
    }

    fn visual_width(&self, arrow: &str) -> usize {
        let plain = self.plain_text(arrow);
        UnicodeWidthStr::width(plain.as_ref())
    }

    fn render_padded(&self, arrow: &str, target_width: usize, color: bool) -> String {
        let plain = self.plain_text(arrow);
        if !color {
            return pad_or_truncate_visual(plain.as_ref(), target_width);
        }

        match self {
            Self::Single { tone, .. } => {
                let padded = pad_or_truncate_visual(plain.as_ref(), target_width);
                wrap_ansi(&padded, *tone)
            }
            Self::Transition { old, new } => {
                let plain_w = UnicodeWidthStr::width(plain.as_ref());
                if plain_w <= target_width {
                    let pad = target_width - plain_w;
                    let mut out = String::with_capacity(plain.len().saturating_add(pad + 32));
                    if !old.is_empty() {
                        out.push_str(ANSI_RED);
                        out.push_str(old);
                        out.push_str(ANSI_RESET);
                    }
                    out.push_str(ANSI_YELLOW);
                    out.push_str(arrow);
                    out.push_str(ANSI_RESET);
                    if !new.is_empty() {
                        out.push_str(ANSI_GREEN);
                        out.push_str(new);
                        out.push_str(ANSI_RESET);
                    }
                    for _ in 0..pad {
                        out.push(' ');
                    }
                    out
                } else {
                    let truncated = pad_or_truncate_visual(plain.as_ref(), target_width);
                    wrap_ansi(&truncated, CellTone::Modified)
                }
            }
        }
    }

    fn render_compact(&self, arrow: &str, max_width: usize, color: bool) -> String {
        let plain = self.plain_text(arrow);
        if !color {
            return truncate_visual_unpadded(plain.as_ref(), max_width);
        }

        match self {
            Self::Single { tone, .. } => {
                let truncated = truncate_visual_unpadded(plain.as_ref(), max_width);
                if truncated.is_empty() {
                    String::new()
                } else {
                    wrap_ansi(&truncated, *tone)
                }
            }
            Self::Transition { old, new } => {
                let plain_w = UnicodeWidthStr::width(plain.as_ref());
                if plain_w <= max_width {
                    let mut out = String::with_capacity(plain.len().saturating_add(32));
                    if !old.is_empty() {
                        out.push_str(ANSI_RED);
                        out.push_str(old);
                        out.push_str(ANSI_RESET);
                    }
                    out.push_str(ANSI_YELLOW);
                    out.push_str(arrow);
                    out.push_str(ANSI_RESET);
                    if !new.is_empty() {
                        out.push_str(ANSI_GREEN);
                        out.push_str(new);
                        out.push_str(ANSI_RESET);
                    }
                    out
                } else {
                    let truncated = truncate_visual_unpadded(plain.as_ref(), max_width);
                    wrap_ansi(&truncated, CellTone::Modified)
                }
            }
        }
    }
}

#[inline]
pub(crate) fn is_bidi_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{061C}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
    )
}

/// Sanitizes inline control characters (`\r\n` / `\r` / `\n` -> `'↵'`, `\t` -> two spaces,
/// stripping other C0/C1 control codes and Unicode Bidi control codepoints) so single-line
/// row borders and banners never wrap, jump, or reverse terminal display direction.
pub fn sanitize_inline_text(raw: &str) -> Cow<'_, str> {
    if !raw.chars().any(|c| c.is_control() || is_bidi_control(c)) {
        return Cow::Borrowed(raw);
    }
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    let _ = chars.next();
                }
                out.push('↵');
            }
            '\n' => out.push('↵'),
            '\t' => out.push_str("  "),
            c if c.is_control() || is_bidi_control(c) => {}
            c => out.push(c),
        }
    }
    Cow::Owned(out)
}

/// Returns `Some(width)` for characters guaranteed to act as additive width boundaries in
/// `unicode_width::UnicodeWidthStr::width` (never interacting with preceding or following chars):
/// - Printable ASCII excluding `'0'..='9'`, `'#'`, `'*'` (which combine with `\u{FE0F}` into width-2 keycaps).
/// - CJK Unified Ideographs (`U+4E00..=U+9FFF`), which always have width 2 and default state.
#[inline]
fn safe_wall_width(ch: char) -> Option<usize> {
    if ch.is_ascii() && !ch.is_ascii_control() && !matches!(ch, '0'..='9' | '#' | '*') {
        Some(UnicodeWidthChar::width(ch).unwrap_or(0))
    } else if ('\u{4E00}'..='\u{9FFF}').contains(&ch) {
        Some(2)
    } else {
        None
    }
}

#[inline]
fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

#[inline]
fn next_char_boundary(s: &str, idx: usize) -> usize {
    match s.get(idx..).and_then(|rest| rest.chars().next()) {
        Some(ch) => idx + ch.len_utf8(),
        None => s.len(),
    }
}

/// Binary-searches the largest UTF-8 char boundary in `span` whose `UnicodeWidthStr::width`
/// does not exceed `budget`, given `lo` with `width(&span[..lo]) <= budget` and `hi <= span.len()`.
fn find_cut_in_span(span: &str, mut lo: usize, mut hi: usize, budget: usize) -> (usize, usize) {
    let mut lo_w = UnicodeWidthStr::width(&span[..lo]);
    if lo_w > budget {
        lo = 0;
        lo_w = 0;
    }
    while lo < hi {
        let raw_mid = lo + (hi - lo) / 2;
        let mut mid = floor_char_boundary(span, raw_mid);
        if mid <= lo {
            mid = next_char_boundary(span, lo);
        }
        if mid >= hi {
            break;
        }
        let w = UnicodeWidthStr::width(&span[..mid]);
        if w <= budget {
            lo = mid;
            lo_w = w;
        } else {
            hi = mid;
        }
    }
    // Handle local non-monotonic width dips (e.g. U+FE0E text presentation or Khmer coeng)
    // where `span[..probe]` dips back to `<= budget` right after `lo`.
    let mut probe = lo;
    let mut steps = 0usize;
    while probe < span.len() && steps < 8 {
        probe = next_char_boundary(span, probe);
        steps += 1;
        let w = UnicodeWidthStr::width(&span[..probe]);
        if w <= budget {
            lo = probe;
            lo_w = w;
        } else if w > budget.saturating_add(4) {
            break;
        }
    }
    (lo, lo_w)
}

/// Finds the longest prefix of already-sanitized `sanitized` fitting within `budget` terminal cells
/// in linear time, returning `(prefix, exact_visual_width, exceeded_budget)`.
///
/// Uses safe additive walls for O(1) per-character progress on ASCII/CJK and exponential doubling
/// probes + bounded binary search on complex spans (combining marks, VS16 keycaps, ZWJ emoji,
/// regional indicators, ligatures) so even 40,000+ zero-width combining runs stay strictly linear.
fn fit_sanitized_prefix(sanitized: &str, budget: usize) -> (&str, usize, bool) {
    if sanitized.is_empty() {
        return ("", 0, false);
    }

    let mut committed_w = 0usize;
    let mut tail_start = 0usize;
    let mut last_ok_rel = 0usize;
    let mut probe_stride = budget.saturating_mul(2).max(8);

    for (byte_idx, ch) in sanitized.char_indices() {
        if let Some(wall_w) = safe_wall_width(ch) {
            if tail_start < byte_idx {
                let span = &sanitized[tail_start..byte_idx];
                let span_w = UnicodeWidthStr::width(span);
                if committed_w.saturating_add(span_w) > budget {
                    let rem = budget.saturating_sub(committed_w);
                    let (cut_rel, cut_w) = find_cut_in_span(span, last_ok_rel, span.len(), rem);
                    let cut_abs = tail_start + cut_rel;
                    return (&sanitized[..cut_abs], committed_w + cut_w, true);
                }
                committed_w += span_w;
            }
            if committed_w.saturating_add(wall_w) > budget {
                return (&sanitized[..byte_idx], committed_w, true);
            }
            committed_w += wall_w;
            tail_start = byte_idx + ch.len_utf8();
            last_ok_rel = 0;
            probe_stride = budget.saturating_sub(committed_w).saturating_mul(2).max(8);
        } else {
            let end_idx = byte_idx + ch.len_utf8();
            let rel_len = end_idx - tail_start;
            if rel_len >= probe_stride {
                let span = &sanitized[tail_start..end_idx];
                let span_w = UnicodeWidthStr::width(span);
                let total_w = committed_w.saturating_add(span_w);
                if total_w > budget.saturating_add(4) {
                    let rem = budget.saturating_sub(committed_w);
                    let (cut_rel, cut_w) = find_cut_in_span(span, last_ok_rel, span.len(), rem);
                    let cut_abs = tail_start + cut_rel;
                    return (&sanitized[..cut_abs], committed_w + cut_w, true);
                }
                if total_w <= budget {
                    last_ok_rel = rel_len;
                }
                probe_stride = rel_len
                    .saturating_mul(2)
                    .max(probe_stride.saturating_add(8));
            }
        }
    }

    if tail_start < sanitized.len() {
        let span = &sanitized[tail_start..];
        let span_w = UnicodeWidthStr::width(span);
        if committed_w.saturating_add(span_w) > budget {
            let rem = budget.saturating_sub(committed_w);
            let (cut_rel, cut_w) = find_cut_in_span(span, last_ok_rel, span.len(), rem);
            let cut_abs = tail_start + cut_rel;
            return (&sanitized[..cut_abs], committed_w + cut_w, true);
        }
        committed_w += span_w;
    }

    (sanitized, committed_w, false)
}

/// Pads or truncates `text` (using `'…'` of width 1 when `width > target_width`) so that
/// `UnicodeWidthStr::width(&result) == target_width` holds unconditionally for every cell,
/// including double-width CJK ideographs, fullwidth punctuation, keycap VS16 sequences,
/// ZWJ emoji, combining marks, and regional indicators.
pub fn pad_or_truncate_visual(text: &str, target_width: usize) -> String {
    if target_width == 0 {
        return String::new();
    }

    let sanitized = sanitize_inline_text(text);
    let (fit, fit_w, exceeded) = fit_sanitized_prefix(sanitized.as_ref(), target_width);
    if !exceeded {
        let pad = target_width.saturating_sub(fit_w);
        let mut out = String::with_capacity(fit.len().saturating_add(pad));
        out.push_str(fit);
        for _ in 0..pad {
            out.push(' ');
        }
        return out;
    }

    if target_width == 1 {
        return "…".to_string();
    }

    let (prefix, prefix_w, _) = fit_sanitized_prefix(sanitized.as_ref(), target_width - 1);
    let final_w = prefix_w.saturating_add(1);
    let pad = target_width.saturating_sub(final_w);
    let mut out = String::with_capacity(prefix.len().saturating_add(3 + pad));
    out.push_str(prefix);
    out.push('…');
    for _ in 0..pad {
        out.push(' ');
    }
    out
}

pub(crate) fn truncate_visual_unpadded(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    let sanitized = sanitize_inline_text(text);
    let (_, _, exceeded) = fit_sanitized_prefix(sanitized.as_ref(), max_width);
    if !exceeded {
        return sanitized.into_owned();
    }
    if max_width == 1 {
        return "…".to_string();
    }

    let (prefix, _, _) = fit_sanitized_prefix(sanitized.as_ref(), max_width - 1);
    let mut out = String::with_capacity(prefix.len().saturating_add(3));
    out.push_str(prefix);
    out.push('…');
    out
}

/// Strips ANSI CSI escape sequences (such as `\x1b[31m` or `\x1b[0m`) from `s`.
pub fn strip_ansi_codes(s: &str) -> String {
    if !s.contains('\x1b') {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            if chars.peek() == Some(&'[') {
                let _ = chars.next();
                for csi_ch in chars.by_ref() {
                    if ('\x40'..='\x7e').contains(&csi_ch) {
                        break;
                    }
                }
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Renders `diff` as a CJK-aligned ANSI terminal string using default [`AnsiOptions`].
pub fn render_ansi(diff: &StructuredDiff, options: &CompareOptions) -> String {
    render_ansi_with_options(diff, options, &AnsiOptions::default())
}

/// Renders `diff` as a CJK-aligned ANSI terminal table (or compact streaming record cards
/// when total visual width exceeds `ansi_opts.max_total_width`).
pub fn render_ansi_with_options(
    diff: &StructuredDiff,
    options: &CompareOptions,
    ansi_opts: &AnsiOptions,
) -> String {
    if diff.columns.is_empty() && diff.rows.is_empty() {
        return String::new();
    }

    let arrow = sanitize_inline_text(&compute_collision_free_arrow(diff)).into_owned();
    let vis_cols = compute_visible_cols(diff, options);
    let vis_rows = compute_visible_rows(diff, options);
    let has_col_schema_change = diff.columns.iter().any(ColumnDiff::has_schema_change);

    if vis_cols.is_empty() && vis_rows.is_empty() && !has_col_schema_change {
        return String::new();
    }

    let eff_min = ansi_opts.min_col_width.max(1);
    let eff_max = ansi_opts.max_col_width.max(eff_min);

    // P2-05: Early lower-bound check before allocating `logical_rows` when the column count alone
    // guarantees that the bordered table exceeds `max_total_width`.
    let min_box_width = vis_cols
        .len()
        .saturating_add(1)
        .saturating_mul(eff_min.saturating_add(3))
        .saturating_add(1);
    if ansi_opts.max_total_width > 0 && min_box_width > ansi_opts.max_total_width {
        return render_compact_streaming(
            diff,
            &vis_cols,
            &vis_rows,
            has_col_schema_change,
            &arrow,
            ansi_opts,
        );
    }

    let logical_rows =
        build_logical_rows(diff, &vis_cols, &vis_rows, has_col_schema_change, &arrow);
    if logical_rows.is_empty() {
        return String::new();
    }

    let tag_col_width = logical_rows
        .iter()
        .map(|r| r.tag.visual_width(&arrow))
        .max()
        .unwrap_or(0)
        .max(eff_min)
        .min(eff_max);

    let mut col_widths = Vec::with_capacity(vis_cols.len().saturating_add(1));
    col_widths.push(tag_col_width);

    for (vis_col_idx, col_item) in vis_cols.iter().enumerate() {
        match col_item {
            VisibleItem::Elided { .. } => {
                col_widths.push(3usize.max(eff_min).min(eff_max));
            }
            VisibleItem::Index(_) => {
                let header_visual_width = logical_rows
                    .iter()
                    .filter(|r| r.band == RowBand::Header)
                    .filter_map(|r| r.cells.get(vis_col_idx))
                    .map(|c| c.visual_width(&arrow))
                    .max()
                    .unwrap_or(0);

                let data_widths: Vec<usize> = logical_rows
                    .iter()
                    .filter(|r| r.band == RowBand::Data && !r.is_elided)
                    .filter_map(|r| r.cells.get(vis_col_idx))
                    .map(|c| c.visual_width(&arrow))
                    .collect();

                let stat_width = compute_mu_plus_2sigma(&data_widths);
                let col_w = stat_width
                    .max(header_visual_width)
                    .max(eff_min)
                    .min(eff_max);
                col_widths.push(col_w);
            }
        }
    }

    let total_visual_width = col_widths
        .iter()
        .fold(1usize, |acc, &w| acc.saturating_add(w).saturating_add(3));

    if ansi_opts.max_total_width > 0 && total_visual_width > ansi_opts.max_total_width {
        render_compact_streaming(
            diff,
            &vis_cols,
            &vis_rows,
            has_col_schema_change,
            &arrow,
            ansi_opts,
        )
    } else {
        render_box_table(&logical_rows, &col_widths, &arrow, ansi_opts.color)
    }
}

fn compute_mu_plus_2sigma(widths: &[usize]) -> usize {
    if widths.is_empty() {
        return 0;
    }
    let count = widths.len() as f64;
    let sum: f64 = widths.iter().map(|&w| w as f64).sum();
    let mean = sum / count;
    let variance = widths
        .iter()
        .map(|&w| {
            let delta = (w as f64) - mean;
            delta * delta
        })
        .sum::<f64>()
        / count;
    let std_dev = variance.max(0.0_f64).sqrt();
    (mean + 2.0_f64 * std_dev).ceil() as usize
}

fn wrap_ansi(text: &str, tone: CellTone) -> String {
    let code = match tone {
        CellTone::Plain => return text.to_owned(),
        CellTone::Added => ANSI_GREEN,
        CellTone::Deleted => ANSI_RED,
        CellTone::Modified => ANSI_YELLOW,
        CellTone::HeaderOrMoved => ANSI_CYAN,
        CellTone::Dim => ANSI_DIM,
    };
    let mut out = String::with_capacity(text.len().saturating_add(12));
    out.push_str(code);
    out.push_str(text);
    out.push_str(ANSI_RESET);
    out
}

fn build_logical_rows(
    diff: &StructuredDiff,
    vis_cols: &[VisibleItem],
    vis_rows: &[VisibleItem],
    has_col_schema_change: bool,
    arrow: &str,
) -> Vec<LogicalRow> {
    let mut out = Vec::with_capacity(
        vis_rows
            .len()
            .saturating_add(usize::from(has_col_schema_change)),
    );

    if has_col_schema_change {
        let mut cells = Vec::with_capacity(vis_cols.len());
        for col_item in vis_cols {
            let cell = match col_item {
                VisibleItem::Elided { .. } => CellContent::Single {
                    text: "...".to_string(),
                    tone: CellTone::Dim,
                },
                VisibleItem::Index(c_idx) => match diff.columns.get(*c_idx) {
                    Some(col) => build_schema_cell(col),
                    None => CellContent::Single {
                        text: String::new(),
                        tone: CellTone::Plain,
                    },
                },
            };
            cells.push(cell);
        }
        out.push(LogicalRow {
            band: RowBand::Header,
            is_elided: false,
            tag: CellContent::Single {
                text: "!".to_string(),
                tone: CellTone::HeaderOrMoved,
            },
            cells,
        });
    }

    for row_item in vis_rows {
        match row_item {
            VisibleItem::Elided { .. } => {
                let cells = (0..vis_cols.len())
                    .map(|_| CellContent::Single {
                        text: "...".to_string(),
                        tone: CellTone::Dim,
                    })
                    .collect();
                out.push(LogicalRow {
                    band: RowBand::Data,
                    is_elided: true,
                    tag: CellContent::Single {
                        text: "...".to_string(),
                        tone: CellTone::Dim,
                    },
                    cells,
                });
            }
            VisibleItem::Index(r_idx) => {
                let Some(row) = diff.rows.get(*r_idx) else {
                    continue;
                };
                if row.kind == RowKind::Header {
                    let is_key_row = match diff.key_row_index {
                        Some(kr) => kr == *r_idx,
                        None => true,
                    };
                    let mut cells = Vec::with_capacity(vis_cols.len());
                    for col_item in vis_cols {
                        let cell = match col_item {
                            VisibleItem::Elided { .. } => CellContent::Single {
                                text: "...".to_string(),
                                tone: CellTone::Dim,
                            },
                            VisibleItem::Index(c_idx) => build_header_cell(
                                row.cells.get(*c_idx),
                                diff.columns.get(*c_idx),
                                is_key_row,
                            ),
                        };
                        cells.push(cell);
                    }
                    let hdr_tag = if is_key_row {
                        "@@".to_string()
                    } else {
                        classify_meta_header_marker(row, arrow)
                    };
                    out.push(LogicalRow {
                        band: RowBand::Header,
                        is_elided: false,
                        tag: CellContent::Single {
                            text: hdr_tag,
                            tone: CellTone::HeaderOrMoved,
                        },
                        cells,
                    });
                } else {
                    let (tag, row_base_tone) = build_data_row_tag(row, arrow);
                    let mut cells = Vec::with_capacity(vis_cols.len());
                    for col_item in vis_cols {
                        let cell = match col_item {
                            VisibleItem::Elided { .. } => CellContent::Single {
                                text: "...".to_string(),
                                tone: CellTone::Dim,
                            },
                            VisibleItem::Index(c_idx) => {
                                let col_moved =
                                    diff.columns.get(*c_idx).is_some_and(|c| c.is_moved);
                                build_data_cell(row.cells.get(*c_idx), row_base_tone, col_moved)
                            }
                        };
                        cells.push(cell);
                    }
                    out.push(LogicalRow {
                        band: RowBand::Data,
                        is_elided: false,
                        tag,
                        cells,
                    });
                }
            }
        }
    }

    out
}

fn build_schema_cell(col: &ColumnDiff) -> CellContent {
    match col.status {
        ColumnStatus::Inserted => CellContent::Single {
            text: "+++".to_string(),
            tone: CellTone::Added,
        },
        ColumnStatus::Deleted => CellContent::Single {
            text: "---".to_string(),
            tone: CellTone::Deleted,
        },
        ColumnStatus::Renamed => {
            let old = sanitize_inline_text(col.old_name.as_deref().unwrap_or(""));
            let text = if col.is_moved {
                format!(":({old})")
            } else {
                format!("({old})")
            };
            CellContent::Single {
                text,
                tone: CellTone::Modified,
            }
        }
        ColumnStatus::Unchanged => {
            if col.is_moved {
                CellContent::Single {
                    text: ":".to_string(),
                    tone: CellTone::HeaderOrMoved,
                }
            } else {
                CellContent::Single {
                    text: String::new(),
                    tone: CellTone::Plain,
                }
            }
        }
    }
}

fn build_header_cell(
    cell: Option<&CellDiff>,
    col: Option<&ColumnDiff>,
    is_key_row: bool,
) -> CellContent {
    match cell {
        Some(CellDiff::Modified { old, new }) => {
            let already_shown_in_schema = is_key_row
                && col.is_some_and(|c| {
                    c.status == ColumnStatus::Renamed
                        && c.old_name.as_deref() == Some(old.as_str())
                        && c.new_name.as_deref() == Some(new.as_str())
                });
            if already_shown_in_schema {
                CellContent::Single {
                    text: sanitize_inline_text(new).into_owned(),
                    tone: CellTone::Modified,
                }
            } else {
                CellContent::Transition {
                    old: sanitize_inline_text(old).into_owned(),
                    new: sanitize_inline_text(new).into_owned(),
                }
            }
        }
        Some(CellDiff::Inserted(s)) => CellContent::Single {
            text: sanitize_inline_text(s).into_owned(),
            tone: CellTone::Added,
        },
        Some(CellDiff::Deleted(s)) => CellContent::Single {
            text: sanitize_inline_text(s).into_owned(),
            tone: CellTone::Deleted,
        },
        Some(CellDiff::Unchanged(s)) => CellContent::Single {
            text: sanitize_inline_text(s).into_owned(),
            tone: CellTone::HeaderOrMoved,
        },
        Some(CellDiff::Absent) | None => CellContent::Single {
            text: String::new(),
            tone: CellTone::Plain,
        },
    }
}

fn build_data_row_tag(row: &RowDiff, arrow: &str) -> (CellContent, CellTone) {
    match row.kind {
        RowKind::Inserted => (
            CellContent::Single {
                text: "+++".to_string(),
                tone: CellTone::Added,
            },
            CellTone::Added,
        ),
        RowKind::Deleted => (
            CellContent::Single {
                text: "---".to_string(),
                tone: CellTone::Deleted,
            },
            CellTone::Deleted,
        ),
        RowKind::Modified => {
            let text = if row.is_moved {
                format!(":{arrow}")
            } else {
                arrow.to_string()
            };
            let base = if row.is_moved {
                CellTone::HeaderOrMoved
            } else {
                CellTone::Plain
            };
            (
                CellContent::Single {
                    text,
                    tone: CellTone::Modified,
                },
                base,
            )
        }
        RowKind::Unchanged | RowKind::Header => {
            if row.is_moved {
                (
                    CellContent::Single {
                        text: ":".to_string(),
                        tone: CellTone::HeaderOrMoved,
                    },
                    CellTone::HeaderOrMoved,
                )
            } else if row.cells.iter().any(|c| matches!(c, CellDiff::Inserted(_))) {
                (
                    CellContent::Single {
                        text: "+".to_string(),
                        tone: CellTone::Added,
                    },
                    CellTone::Plain,
                )
            } else {
                (
                    CellContent::Single {
                        text: String::new(),
                        tone: CellTone::Plain,
                    },
                    CellTone::Plain,
                )
            }
        }
    }
}

fn build_data_cell(
    cell: Option<&CellDiff>,
    row_base_tone: CellTone,
    col_moved: bool,
) -> CellContent {
    match cell {
        Some(CellDiff::Modified { old, new }) => CellContent::Transition {
            old: sanitize_inline_text(old).into_owned(),
            new: sanitize_inline_text(new).into_owned(),
        },
        Some(CellDiff::Inserted(s)) => CellContent::Single {
            text: sanitize_inline_text(s).into_owned(),
            tone: CellTone::Added,
        },
        Some(CellDiff::Deleted(s)) => CellContent::Single {
            text: sanitize_inline_text(s).into_owned(),
            tone: CellTone::Deleted,
        },
        Some(CellDiff::Unchanged(s)) => {
            let tone = if row_base_tone != CellTone::Plain {
                row_base_tone
            } else if col_moved {
                CellTone::HeaderOrMoved
            } else {
                CellTone::Plain
            };
            CellContent::Single {
                text: sanitize_inline_text(s).into_owned(),
                tone,
            }
        }
        Some(CellDiff::Absent) | None => CellContent::Single {
            text: String::new(),
            tone: CellTone::Plain,
        },
    }
}

fn render_box_table(rows: &[LogicalRow], col_widths: &[usize], arrow: &str, color: bool) -> String {
    let mut out = String::new();
    append_horizontal_border(&mut out, col_widths, '┌', '┬', '┐');

    let header_count = rows
        .iter()
        .take_while(|r| r.band == RowBand::Header)
        .count();
    let has_data = header_count < rows.len();

    for (idx, row) in rows.iter().enumerate() {
        append_box_row(&mut out, row, col_widths, arrow, color);
        if header_count > 0 && idx + 1 == header_count && has_data {
            append_horizontal_border(&mut out, col_widths, '├', '┼', '┤');
        }
    }

    append_horizontal_border(&mut out, col_widths, '└', '┴', '┘');
    out
}

fn append_horizontal_border(
    out: &mut String,
    col_widths: &[usize],
    left: char,
    mid: char,
    right: char,
) {
    out.push(left);
    for (idx, &w) in col_widths.iter().enumerate() {
        if idx > 0 {
            out.push(mid);
        }
        for _ in 0..w.saturating_add(2) {
            out.push('─');
        }
    }
    out.push(right);
    out.push('\n');
}

fn append_box_row(
    out: &mut String,
    row: &LogicalRow,
    col_widths: &[usize],
    arrow: &str,
    color: bool,
) {
    let tag_w = col_widths.first().copied().unwrap_or(1);
    out.push('│');
    out.push(' ');
    out.push_str(&row.tag.render_padded(arrow, tag_w, color));
    out.push(' ');

    for (idx, cell) in row.cells.iter().enumerate() {
        let col_w = col_widths.get(idx + 1).copied().unwrap_or(1);
        out.push('│');
        out.push(' ');
        out.push_str(&cell.render_padded(arrow, col_w, color));
        out.push(' ');
    }
    out.push('│');
    out.push('\n');
}

fn push_compact_banner(
    out: &mut String,
    banner: &str,
    tone: CellTone,
    max_total_width: usize,
    color: bool,
) {
    let fitted = if max_total_width > 0 {
        Cow::Owned(truncate_visual_unpadded(banner, max_total_width))
    } else {
        Cow::Borrowed(banner)
    };
    if color {
        out.push_str(&wrap_ansi(fitted.as_ref(), tone));
    } else {
        out.push_str(fitted.as_ref());
    }
    out.push('\n');
}

#[allow(clippy::too_many_arguments)]
fn push_compact_kv(
    out: &mut String,
    label: &str,
    label_width: usize,
    cell: &CellContent,
    arrow: &str,
    val_max_width: usize,
    max_total_width: usize,
    color: bool,
) {
    if max_total_width > 0 && max_total_width < 10 {
        let plain_val = cell.plain_text(arrow);
        let raw_line = format!("{label}:{plain_val}");
        let fitted = truncate_visual_unpadded(&raw_line, max_total_width);
        let tone = match cell {
            CellContent::Single { tone, .. } => *tone,
            CellContent::Transition { .. } => CellTone::Modified,
        };
        if color && !fitted.is_empty() {
            out.push_str(&wrap_ansi(&fitted, tone));
        } else {
            out.push_str(&fitted);
        }
        out.push('\n');
        return;
    }

    let padded_label = pad_or_truncate_visual(label, label_width);
    out.push_str("  ");
    out.push_str(&padded_label);
    out.push_str(" : ");
    out.push_str(&cell.render_compact(arrow, val_max_width, color));
    out.push('\n');
}

fn render_compact_streaming(
    diff: &StructuredDiff,
    vis_cols: &[VisibleItem],
    vis_rows: &[VisibleItem],
    has_col_schema_change: bool,
    arrow: &str,
    ansi_opts: &AnsiOptions,
) -> String {
    let color = ansi_opts.color;
    let eff_min = ansi_opts.min_col_width.max(1);
    let eff_max = ansi_opts.max_col_width.max(eff_min);
    let max_total = ansi_opts.max_total_width;

    let label_cap = if max_total == 0 {
        eff_max
    } else {
        ((max_total.saturating_sub(6)) / 2).max(1).min(eff_max)
    };
    let col_labels: Vec<String> = vis_cols
        .iter()
        .map(|item| match item {
            VisibleItem::Elided { .. } => "...".to_string(),
            VisibleItem::Index(c_idx) => match diff.columns.get(*c_idx) {
                Some(col) => match col.display_name().filter(|s| !s.is_empty()) {
                    Some(name) => sanitize_inline_text(name).into_owned(),
                    None => format!("#{c_idx}"),
                },
                None => format!("#{c_idx}"),
            },
        })
        .collect();

    let label_width = col_labels
        .iter()
        .map(|s| UnicodeWidthStr::width(s.as_str()))
        .max()
        .unwrap_or(eff_min)
        .max(eff_min.min(label_cap))
        .min(label_cap);

    // Prefix before value is `"  " + padded_label + " : "` -> `label_width + 5` visual cols.
    let prefix_visual = label_width.saturating_add(5);
    let val_max_width = if max_total == 0 {
        eff_max
    } else {
        max_total.saturating_sub(prefix_visual).max(1).min(eff_max)
    };

    let has_non_header_vis_rows = vis_rows.iter().any(|item| match item {
        VisibleItem::Elided { .. } => true,
        VisibleItem::Index(r_idx) => diff
            .rows
            .get(*r_idx)
            .is_some_and(|r| r.kind != RowKind::Header),
    });

    let mut out = String::new();

    if has_col_schema_change {
        push_compact_banner(
            &mut out,
            "── [!] Schema ──",
            CellTone::HeaderOrMoved,
            max_total,
            color,
        );

        for (vis_idx, col_item) in vis_cols.iter().enumerate() {
            let VisibleItem::Index(c_idx) = col_item else {
                continue;
            };
            let Some(col) = diff.columns.get(*c_idx).filter(|c| c.has_schema_change()) else {
                continue;
            };
            let marker = build_schema_cell(col);
            let label = col_labels.get(vis_idx).map_or("", String::as_str);
            push_compact_kv(
                &mut out,
                label,
                label_width,
                &marker,
                arrow,
                val_max_width,
                max_total,
                color,
            );
        }
    }

    for row_item in vis_rows {
        match row_item {
            VisibleItem::Elided { skipped } => {
                let line = format!("── ... ({skipped} unchanged rows) ──");
                push_compact_banner(&mut out, &line, CellTone::Dim, max_total, color);
            }
            VisibleItem::Index(r_idx) => {
                let Some(row) = diff.rows.get(*r_idx) else {
                    continue;
                };
                if row.kind == RowKind::Header {
                    let is_key_row = match diff.key_row_index {
                        Some(kr) => kr == *r_idx,
                        None => false,
                    };
                    if is_key_row && !row.has_changes() && has_non_header_vis_rows {
                        continue;
                    }
                    let hdr_tag = if is_key_row {
                        "@@".to_string()
                    } else {
                        classify_meta_header_marker(row, arrow)
                    };
                    let banner = format!("── [{hdr_tag} Header #{}] ──", r_idx + 1);
                    push_compact_banner(
                        &mut out,
                        &banner,
                        CellTone::HeaderOrMoved,
                        max_total,
                        color,
                    );

                    for (vis_idx, col_item) in vis_cols.iter().enumerate() {
                        let label = col_labels.get(vis_idx).map_or("", String::as_str);
                        let cell = match col_item {
                            VisibleItem::Elided { skipped } => CellContent::Single {
                                text: format!("({skipped} unchanged cols)"),
                                tone: CellTone::Dim,
                            },
                            VisibleItem::Index(c_idx) => build_header_cell(
                                row.cells.get(*c_idx),
                                diff.columns.get(*c_idx),
                                is_key_row,
                            ),
                        };
                        push_compact_kv(
                            &mut out,
                            label,
                            label_width,
                            &cell,
                            arrow,
                            val_max_width,
                            max_total,
                            color,
                        );
                    }
                } else {
                    let (tag_content, row_base_tone) = build_data_row_tag(row, arrow);
                    let tag_str = tag_content.plain_text(arrow);
                    let coord = format_row_coord(row, *r_idx);
                    let banner_tone = match row.kind {
                        RowKind::Inserted => CellTone::Added,
                        RowKind::Deleted => CellTone::Deleted,
                        RowKind::Modified => CellTone::Modified,
                        RowKind::Unchanged | RowKind::Header => {
                            if row.is_moved {
                                CellTone::HeaderOrMoved
                            } else {
                                CellTone::Plain
                            }
                        }
                    };
                    let banner = if tag_str.is_empty() {
                        format!("── [Row {coord}] ──")
                    } else {
                        format!("── [{tag_str} Row {coord}] ──")
                    };
                    push_compact_banner(&mut out, &banner, banner_tone, max_total, color);

                    for (vis_idx, col_item) in vis_cols.iter().enumerate() {
                        let label = col_labels.get(vis_idx).map_or("", String::as_str);
                        let cell = match col_item {
                            VisibleItem::Elided { skipped } => CellContent::Single {
                                text: format!("({skipped} unchanged cols)"),
                                tone: CellTone::Dim,
                            },
                            VisibleItem::Index(c_idx) => {
                                let col_moved =
                                    diff.columns.get(*c_idx).is_some_and(|c| c.is_moved);
                                build_data_cell(row.cells.get(*c_idx), row_base_tone, col_moved)
                            }
                        };
                        push_compact_kv(
                            &mut out,
                            label,
                            label_width,
                            &cell,
                            arrow,
                            val_max_width,
                            max_total,
                            color,
                        );
                    }
                }
            }
        }
    }

    out
}

fn format_row_coord(row: &RowDiff, unified_idx: usize) -> String {
    match (row.unit.left, row.unit.right) {
        (Some(l), Some(r)) if l == r => format!("#{}", r + 1),
        (Some(l), Some(r)) => format!("#{}->#{}", l + 1, r + 1),
        (None, Some(r)) => format!("+#{}", r + 1),
        (Some(l), None) => format!("-#{}", l + 1),
        (None, None) => format!("#{}", unified_idx + 1),
    }
}

#[cfg(test)]
mod tests {
    use sheetsense_core::{compare_tables, DenseTable};

    use super::*;

    fn make_table(rows: &[&[&str]]) -> DenseTable {
        DenseTable::new(
            rows.iter()
                .map(|r| r.iter().map(|c| (*c).to_string()).collect())
                .collect(),
        )
    }

    fn pipe_visual_positions(line: &str) -> Vec<usize> {
        let mut positions = Vec::new();
        let mut prefix = String::new();
        for ch in line.chars() {
            if ch == '│' {
                positions.push(UnicodeWidthStr::width(prefix.as_str()));
            }
            prefix.push(ch);
        }
        positions
    }

    #[test]
    fn test_pad_or_truncate_visual_unconditional_width_invariant() {
        let samples = [
            "",
            "ASCII",
            "铁剑",
            "传说中的无尽深渊巨龙之剑",
            "Mix中英123！（全角）",
            "🗡️🔥🚀✨",
            "❤️警告⚠️",
            "Cafe\u{0301} résumé",
            "第一行\r\n\t第二行\n第三行",
        ];

        for sample in samples {
            for target_w in 0..=28 {
                let formatted = pad_or_truncate_visual(sample, target_w);
                assert!(
                    !formatted.contains('\n')
                        && !formatted.contains('\r')
                        && !formatted.contains('\t'),
                    "control characters must be sanitized: {formatted:?}"
                );
                assert_eq!(
                    UnicodeWidthStr::width(formatted.as_str()),
                    target_w,
                    "visual width mismatch for sample={sample:?}, target_w={target_w}, got={formatted:?}"
                );
            }
        }

        // Critical odd-width CJK boundary check: "中文测试" (width 8) into target_width 6
        // fits "中文" (4) + "…" (1) + " " (1) == 6!
        let odd_cjk = pad_or_truncate_visual("中文测试", 6);
        assert_eq!(odd_cjk, "中文… ");
        assert_eq!(UnicodeWidthStr::width(odd_cjk.as_str()), 6);
    }

    #[test]
    fn test_mixed_cjk_ascii_emoji_and_truncated_border_alignment() {
        let left = make_table(&[
            &["编号", "武器名称", "品质", "攻击", "详细描述"],
            &["1", "铁剑", "普通", "10", "新手村铁匠铺打造的基础铁剑"],
            &["2", "🔥赤焰刀 Lv1->Lv2", "稀有", "45", "附带火焰伤害\r\n\t可进阶武器"],
            &["3", "木棒", "破旧", "3", "将被删除的旧武器"],
            &["4", "银枪", "精良", "28", "保持不变的第一把长枪"],
            &["5", "金弓", "史诗", "52", "保持不变的第二把长弓"],
            &["6", "圣盾", "传说", "15", "保持不变的第三面盾牌"],
            &[
                "7",
                "🗡️无尽深渊古龙神剑",
                "神话",
                "99",
                "这是一段极其冗长的中文与Emoji🚀混合武器背景故事说明文本，专门用于测试终端列宽截断与双宽字符边界空格补齐对齐效果",
            ],
        ]);

        let right = make_table(&[
            &["编号", "装备名称", "品质", "攻击", "详细描述", "暴击率"],
            &[
                "7",
                "🗡️无尽深渊古龙神剑",
                "神话",
                "120",
                "这是一段极其冗长的中文与Emoji🚀混合武器背景故事说明文本，专门用于测试终端列宽截断与双宽字符边界空格补齐对齐效果",
                "25%",
            ],
            &["1", "精钢剑", "精良", "18", "新手村铁匠铺打造的基础铁剑", "5%"],
            &["2", "🔥赤焰刀 Lv1->Lv2", "稀有", "45", "附带火焰伤害\r\n\t可进阶武器", "10%"],
            &["4", "银枪", "精良", "28", "保持不变的第一把长枪", ""],
            &["5", "金弓", "史诗", "52", "保持不变的第二把长弓", ""],
            &["6", "圣盾", "传说", "15", "保持不变的第三面盾牌", ""],
            &["8", "✨星辰法杖", "传说", "88", "全新新增的魔法武器", "20%"],
        ]);

        let opts = CompareOptions {
            show_unchanged_rows: false,
            context_rows: 1,
            show_unchanged_cols: true,
            ..CompareOptions::default()
        };
        let diff = compare_tables(&left, &right, &opts).structured;

        let ansi_opts_color = AnsiOptions {
            color: true,
            min_col_width: 3,
            max_col_width: 26,
            max_total_width: 240,
        };
        let ansi_opts_plain = AnsiOptions {
            color: false,
            ..ansi_opts_color
        };

        let colored = render_ansi_with_options(&diff, &opts, &ansi_opts_color);
        let uncolored = render_ansi_with_options(&diff, &opts, &ansi_opts_plain);

        // Verify ANSI SGR sequences are emitted for added, deleted, modified, header/moved, and dim
        assert!(colored.contains(ANSI_GREEN));
        assert!(colored.contains(ANSI_RED));
        assert!(colored.contains(ANSI_YELLOW));
        assert!(colored.contains(ANSI_CYAN));
        assert!(colored.contains(ANSI_DIM));

        // Stripping ANSI escape sequences must match uncolored output identically!
        let stripped = strip_ansi_codes(&colored);
        assert_eq!(stripped, uncolored);

        let lines: Vec<&str> = stripped.lines().collect();
        assert!(lines.len() >= 6);

        // Every single line (borders and content rows) must have identical visual width!
        let expected_total_width = UnicodeWidthStr::width(lines[0]);
        for (line_idx, &line) in lines.iter().enumerate() {
            assert_eq!(
                UnicodeWidthStr::width(line),
                expected_total_width,
                "line {line_idx} total visual width mismatch: {line}"
            );
        }

        // Every content row containing `│` must have `│` at 100% identical visual column offsets!
        let content_rows: Vec<&str> = lines.iter().copied().filter(|l| l.contains('│')).collect();
        assert!(content_rows.len() >= 4);
        let expected_pipes = pipe_visual_positions(content_rows[0]);
        assert!(expected_pipes.len() >= 7);

        for (row_idx, &row_line) in content_rows.iter().enumerate() {
            assert_eq!(
                pipe_visual_positions(row_line),
                expected_pipes,
                "row {row_idx} pipe border positions misaligned:\n{}\n{}",
                content_rows[0],
                row_line
            );
        }
    }

    #[test]
    fn test_mu_plus_2sigma_caps_outlier_column_width() {
        let mut left_rows: Vec<Vec<String>> = vec![vec!["id".into(), "note".into()]];
        let mut right_rows: Vec<Vec<String>> = vec![vec!["id".into(), "note".into()]];

        for i in 1..=30 {
            left_rows.push(vec![i.to_string(), "短文本".into()]);
            right_rows.push(vec![i.to_string(), "短文本".into()]);
        }
        // Single 44-wide inserted outlier row while max_col_width = 48:
        // mu + 2*sigma = ceil(7.23 + 2 * 6.71) = 21, total table width = 37 (< 45).
        right_rows.push(vec![
            "31".into(),
            "这是一条非常非常长但只出现一次的异常新备注内容".into(),
        ]);

        let left = DenseTable::new(left_rows);
        let right = DenseTable::new(right_rows);
        let opts = CompareOptions {
            show_unchanged_rows: true,
            ..CompareOptions::default()
        };
        let diff = compare_tables(&left, &right, &opts).structured;

        let rendered = render_ansi_with_options(
            &diff,
            &opts,
            &AnsiOptions {
                color: false,
                min_col_width: 3,
                max_col_width: 48,
                max_total_width: 180,
            },
        );

        let first_line = rendered.lines().next().expect("non-empty output");
        assert!(UnicodeWidthStr::width(first_line) < 45);
        assert!(rendered.contains('…'));
    }

    #[test]
    fn test_compact_streaming_fallback_when_max_total_width_is_small() {
        let left = make_table(&[
            &["id", "角色名", "职业", "生命值", "攻击力", "防御力"],
            &["1", "亚瑟", "圣骑士", "1200", "85", "90"],
            &["2", "梅林", "大法师", "680", "150", "40"],
            &["3", "兰斯洛特", "剑圣", "950", "130", "70"],
        ]);
        let right = make_table(&[
            &[
                "id",
                "角色名",
                "职业",
                "生命值",
                "物理攻击",
                "防御力",
                "速度",
            ],
            &["1", "亚瑟", "圣骑士", "1350", "95", "90", "60"],
            &["2", "梅林", "大法师", "680", "150", "40", "75"],
            &["4", "加拉哈德", "守护者", "1500", "70", "120", "50"],
        ]);

        let opts = CompareOptions::default();
        let diff = compare_tables(&left, &right, &opts).structured;

        let narrow_color = AnsiOptions {
            color: true,
            min_col_width: 3,
            max_col_width: 32,
            max_total_width: 48,
        };
        let narrow_plain = AnsiOptions {
            color: false,
            ..narrow_color
        };

        let out_color = render_ansi_with_options(&diff, &opts, &narrow_color);
        let out_plain = render_ansi_with_options(&diff, &opts, &narrow_plain);

        assert_eq!(strip_ansi_codes(&out_color), out_plain);
        // Must switch to compact record/card mode (no `│` box grid borders)
        assert!(!out_plain.contains('│'));
        assert!(out_plain.contains("── [!] Schema ──"));
        assert!(out_plain.contains("── [-> Row #2] ──"));
        assert!(out_plain.contains("── [--- Row -#4] ──"));
        assert!(out_plain.contains("── [+++ Row +#4] ──"));
        assert!(out_plain.contains("1200->1350"));
    }

    #[test]
    fn test_empty_diff_degenerate_options_and_malformed_ansi_strip() {
        let empty = DenseTable::empty();
        let diff = compare_tables(&empty, &empty, &CompareOptions::default()).structured;
        assert_eq!(render_ansi(&diff, &CompareOptions::default()), "");

        // Inverted min_col_width > max_col_width must never panic (`Ord::clamp` trap avoided)
        let left = make_table(&[&["a", "b"], &["1", "2"]]);
        let right = make_table(&[&["a", "b"], &["1", "3"]]);
        let diff2 = compare_tables(&left, &right, &CompareOptions::default()).structured;
        let weird_opts = AnsiOptions {
            color: true,
            min_col_width: 40,
            max_col_width: 5,
            max_total_width: 200,
        };
        let out = render_ansi_with_options(&diff2, &CompareOptions::default(), &weird_opts);
        assert!(!out.is_empty());

        // Incomplete trailing CSI sequences must never panic
        assert_eq!(strip_ansi_codes("abc\x1b[31m红\x1b[0m\x1b[3"), "abc红");
        assert_eq!(strip_ansi_codes("trailing_esc\x1b"), "trailing_esc");
    }

    #[test]
    fn test_n13_visual_width_invariant_keycaps_vs16_zwj_regional_and_linear_combining() {
        let samples = [
            "1\u{fe0f}2\u{fe0f}3\u{fe0f}4\u{fe0f}5\u{fe0f}6\u{fe0f}",
            "#\u{FE0F}\u{20E3}#\u{FE0F}\u{20E3}#\u{FE0F}\u{20E3}abcdef",
            "*\u{FE0F}\u{20E3}0\u{FE0F}\u{20E3}9\u{FE0F}\u{20E3}xyz",
            "a\u{FE0F}b\u{FE0F}c\u{FE0F}d\u{FE0F}e\u{FE0F}",
            "\u{2764}\u{FE0F}\u{2764}\u{FE0F}\u{2764}\u{FE0F}\u{2764}\u{FE0F}",
            "😀\u{FE0E}😀\u{FE0E}😀\u{FE0E}😀\u{FE0E}",
            "中\u{FE0F}文\u{FE0E}中\u{20DD}文字字字",
            "👩‍👩‍👧‍👦👩‍👩‍👧‍👦👩‍👩‍👧‍👦xx",
            "👋🏽👋🏽👋🏽👋🏽hello",
            "🇨🇳🇺🇸🇯🇵🇩🇪abc",
            "a\u{0301}\u{0301}b\u{0301}c\u{0301}d\u{0301}e\u{0301}f",
            "\u{1100}\u{1161}\u{11A8}\u{1100}\u{1161}\u{11A8}\u{1100}\u{1161}abc",
            "ل\u{0627}ل\u{0627}ل\u{0627}ل\u{0627}abc",
            "x\u{200D}y\u{200D}z\u{200D}w\u{200D}",
            "\u{1F468}\u{200D}a\u{1F468}\u{200D}b",
            "ｆｕｌｌｗｉｄｔｈ全角ＡＢＣ",
            "\u{00AD}\u{00AD}abc\u{00AD}def",
        ];

        for sample in samples {
            for w in 0..=16 {
                let out = pad_or_truncate_visual(sample, w);
                assert_eq!(
                    UnicodeWidthStr::width(out.as_str()),
                    w,
                    "pad_or_truncate_visual invariant broken for sample={sample:?} w={w} out={out:?}"
                );
                let unpadded = truncate_visual_unpadded(sample, w);
                assert!(
                    UnicodeWidthStr::width(unpadded.as_str()) <= w,
                    "truncate_visual_unpadded exceeded w={w} for sample={sample:?} out={unpadded:?}"
                );
            }
        }

        // Regression check for Case 106 specifically:
        let case106 =
            pad_or_truncate_visual("1\u{fe0f}2\u{fe0f}3\u{fe0f}4\u{fe0f}5\u{fe0f}6\u{fe0f}", 7);
        assert_eq!(UnicodeWidthStr::width(case106.as_str()), 7);

        // Case 105: 40,000 combining marks + visible suffix must complete in linear time
        // and preserve exact width, and a 40,000 combining-mark string that fits must NOT add `…`.
        let combining_only = format!("a{}", "\u{0301}".repeat(40_000));
        let fit = pad_or_truncate_visual(&combining_only, 10);
        assert_eq!(UnicodeWidthStr::width(fit.as_str()), 10);
        assert!(!fit.contains('…'));

        for zero_width in ['\u{0301}', '\u{200B}', '\u{FE0F}'] {
            let mut long_cell = String::with_capacity(40_000 * 3 + 201);
            long_cell.push('a');
            for _ in 0..40_000 {
                long_cell.push(zero_width);
            }
            for _ in 0..200 {
                long_cell.push('z');
            }
            let out = pad_or_truncate_visual(&long_cell, 48);
            assert_eq!(UnicodeWidthStr::width(out.as_str()), 48);
            assert!(out.ends_with('…'));
        }
    }

    #[test]
    fn test_n15_sanitize_inline_text_strips_bidi_control_codepoints() {
        let bidi_chars = [
            '\u{061C}', '\u{200E}', '\u{200F}', '\u{202A}', '\u{202B}', '\u{202C}', '\u{202D}',
            '\u{202E}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}',
        ];
        let mut nasty = String::from("Bidi");
        for ch in bidi_chars {
            nasty.push(ch);
        }
        nasty.push_str("gnp.exe");

        let sanitized = sanitize_inline_text(&nasty);
        assert_eq!(sanitized.as_ref(), "Bidignp.exe");
        for ch in bidi_chars {
            assert!(
                !sanitized.contains(ch),
                "bidi char U+{:04X} leaked",
                ch as u32
            );
        }

        // Also ensure full ANSI table output never leaks Bidi controls.
        let left = make_table(&[&["id", "file"], &["1", "safe.png"]]);
        let right = make_table(&[&["id", "file"], &["1", "Bidi\u{202E}gnp.exe"]]);
        let diff = compare_tables(&left, &right, &CompareOptions::default()).structured;
        let ansi = render_ansi(&diff, &CompareOptions::default());
        assert!(!ansi.contains('\u{202E}'));
        assert!(ansi.contains("Bidignp.exe"));
    }
}
