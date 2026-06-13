//! Converting a transcript selection to clipboard text.
//!
//! Copy is driven by a content-relative selection (`TranscriptSelectionPoint`),
//! but the transcript is rendered with styling and wrapping for the TUI. This
//! module reconstructs clipboard text from the rendered transcript lines while
//! preserving user expectations:
//!
//! - Soft-wrapped prose is treated as a single logical line when copying.
//! - Code blocks preserve meaningful indentation.
//! - Markdown “source markers” are emitted when copying (backticks for inline
//!   code, triple-backtick fences for code blocks) even if the on-screen
//!   rendering is styled differently.
//!
//! ## Inputs and invariants
//!
//! Clipboard reconstruction is performed over the same *visual lines* that are
//! rendered in the transcript viewport:
//!
//! - `lines`: wrapped transcript `Line`s, including the gutter spans.
//! - `joiner_before`: a parallel vector describing which wrapped lines are
//!   *soft wrap* continuations (and what to insert at the wrap boundary).
//! - `(line_index, column)` selection points in *content space* (columns exclude
//!   the gutter).
//!
//! Callers must keep `lines` and `joiner_before` aligned. In practice, `App`
//! obtains both from `transcript_render`, which itself builds from each cell's
//! `HistoryCell::transcript_lines_with_joiners` implementation.
//!
//! ## Style-derived Markdown cues
//!
//! For fidelity, we copy Markdown source markers even though the viewport may
//! render content using styles instead of literal characters. Today, the copy
//! logic derives "inline code" and "code block" boundaries from the styling we
//! apply during rendering (currently cyan spans/lines).
//!
//! If transcript styling changes (for example, if code blocks stop using cyan),
//! update `is_code_block_line` and [`span_is_inline_code`] so clipboard output
//! continues to match user expectations.
//!
//! The caller can choose whether copy covers only the visible viewport range
//! (by passing `visible_start..visible_end`) or spans the entire transcript
//! (by passing `0..lines.len()`).
//!
//! UI affordances (keybinding detection and the on-screen "copy" pill) live in
//! `transcript_copy_ui`.

use ratatui::text::Line;
use ratatui::text::Span;

use crate::history_cell::HistoryCell;
use crate::transcript_selection::TRANSCRIPT_GUTTER_COLS;
use crate::transcript_selection::TranscriptSelection;
use crate::transcript_selection::TranscriptSelectionPoint;
use std::sync::Arc;

/// Render the current transcript selection into clipboard text.
///
/// This is the `App`-level helper: it rebuilds wrapped transcript lines using
/// the same rules as the on-screen viewport and then applies
/// [`selection_to_copy_text`] across the full transcript range (including
/// off-screen lines).
pub(crate) fn selection_to_copy_text_for_cells(
    cells: &[Arc<dyn HistoryCell>],
    selection: TranscriptSelection,
    width: u16,
) -> Option<String> {
    let (anchor, head) = selection.anchor.zip(selection.head)?;

    let transcript = crate::transcript_render::build_wrapped_transcript_lines(cells, width);
    let total_lines = transcript.lines.len();
    if total_lines == 0 {
        return None;
    }

    selection_to_copy_text(
        &transcript.lines,
        &transcript.joiner_before,
        anchor,
        head,
        0,
        total_lines,
        width,
    )
}

/// Render the selected region into clipboard text.
///
/// `lines` must be the wrapped transcript lines as rendered by the TUI,
/// including the leading gutter spans. `start`/`end` columns are expressed in
/// content-space (excluding the gutter), and will be ordered internally if the
/// endpoints are reversed.
///
/// `joiner_before[i]` is the exact string to insert *before* `lines[i]` when
/// it is a continuation of a soft-wrapped prose line. This enables copy to
/// treat soft-wrapped prose as a single logical line.
///
/// Notes:
///
/// - For code/preformatted runs, copy is permitted to extend beyond the
///   viewport width when the user selects “to the right edge”, so we avoid
///   producing truncated logical lines in narrow terminals.
/// - Markdown markers are derived from render-time styles (see module docs).
/// - Column math is display-width-aware (wide glyphs count as multiple columns).
///
/// Returns `None` if the inputs imply an empty selection or if `width` is too
/// small to contain the gutter plus at least one content column.
pub(crate) fn selection_to_copy_text(
    lines: &[Line<'static>],
    joiner_before: &[Option<String>],
    start: TranscriptSelectionPoint,
    end: TranscriptSelectionPoint,
    visible_start: usize,
    visible_end: usize,
    width: u16,
) -> Option<String> {
    use ratatui::style::Color;

    if width <= TRANSCRIPT_GUTTER_COLS {
        return None;
    }

    // Selection points are expressed in content-relative coordinates and may be provided in either
    // direction (dragging "backwards"). Normalize to a forward `(start, end)` pair so the rest of
    // the logic can assume `start <= end`.
    let (start, end) = order_points(start, end);
    if start == end {
        return None;
    }

    // Transcript `Line`s include a left gutter (bullet/prefix space). Selection columns exclude the
    // gutter, so we translate selection columns to absolute columns by adding `base_x`.
    let base_x = TRANSCRIPT_GUTTER_COLS;
    let max_x = width.saturating_sub(1);

    let mut out = String::new();
    let mut prev_selected_line: Option<usize> = None;

    // We emit Markdown fences around runs of code/preformatted visual lines so:
    // - the clipboard captures source-style markers (` ``` `) even if the viewport is stylized
    // - indentation is preserved and paste is stable in editors
    let mut in_code_run = false;

    // `wrote_any` lets us handle separators (newline or soft-wrap joiner) without special-casing
    // "first output line" at every decision point.
    let mut wrote_any = false;

    for line_index in visible_start..visible_end {
        // Only consider lines that intersect the selection's line range. (Selection endpoints are
        // clamped elsewhere; if the indices don't exist, `lines.get(...)` returns `None`.)
        if line_index < start.line_index || line_index > end.line_index {
            continue;
        }

        let line = lines.get(line_index)?;

        // Code blocks (and other preformatted content) are detected via styling and copied as
        // "verbatim lines" (no inline Markdown re-encoding). This also enables special handling for
        // narrow terminals: selecting "to the right edge" should copy the full logical line, not a
        // viewport-truncated slice.
        let is_code_block_line = line.style.fg == Some(Color::Cyan);

        // Flatten the line once. All copy-text bytes for this line are sliced out of `flat`,
        // never reconstructed from per-span display-width arithmetic — that's what guarantees
        // the clipboard receives a valid `&str` rather than a `String` whose bytes happen to be
        // valid UTF-8 but represent the wrong characters (the CJK-mojibake failure mode).
        let flat = line_to_flat(line);
        let text_end_unclamped = last_non_space_col(flat.as_str());
        let text_end = text_end_unclamped.map(|c| c.min(max_x));

        // Convert selection endpoints into a selection range for this specific visual line:
        // - first line clamps the start column
        // - last line clamps the end column
        // - intermediate lines select the full line.
        let line_start_col = if line_index == start.line_index {
            start.column
        } else {
            0
        };
        let line_end_col = if line_index == end.line_index {
            end.column
        } else {
            max_x.saturating_sub(base_x)
        };

        let from_col = base_x.saturating_add(line_start_col).min(max_x);

        // For code/preformatted lines, treat "selection ends at the viewport edge" as a special
        // "copy to end of logical line" case (using the unclamped content end). This prevents
        // narrow terminals from producing truncated clipboard content when the user drags to the
        // right edge.
        let to_col_opt: Option<u16> = if is_code_block_line {
            if line_end_col >= max_x.saturating_sub(base_x) {
                text_end_unclamped
            } else {
                let end_col = base_x.saturating_add(line_end_col);
                text_end_unclamped.map(|t| end_col.min(t))
            }
        } else {
            let end_col = base_x.saturating_add(line_end_col).min(max_x);
            text_end.map(|t| end_col.min(t))
        };

        // Build the copy text by char-boundary slicing the flattened line, then (for prose)
        // re-emitting Markdown markers based on span styles within the visible byte range.
        let line_text = match to_col_opt {
            Some(to_col) if from_col <= to_col => {
                match byte_range_for_cols(flat.as_str(), from_col, to_col) {
                    Some(range) => {
                        if is_code_block_line {
                            flat[range].to_string()
                        } else {
                            line_to_markdown_in_range(line, flat.as_str(), range)
                        }
                    }
                    None => String::new(),
                }
            }
            _ => String::new(),
        };

        // Track transitions into/out of code/preformatted runs and emit triple-backtick fences.
        // We always separate a code run from prior prose with a newline.
        if is_code_block_line && !in_code_run {
            if wrote_any {
                out.push('\n');
            }
            out.push_str("```");
            out.push('\n');
            in_code_run = true;
            prev_selected_line = None;
            wrote_any = true;
        } else if !is_code_block_line && in_code_run {
            out.push('\n');
            out.push_str("```");
            out.push('\n');
            in_code_run = false;
            prev_selected_line = None;
            wrote_any = true;
        }

        // When copying inside a code run, every selected visual line becomes a literal line inside
        // the fence (no soft-wrap joining). We preserve explicit blank lines by writing empty
        // strings as a line.
        if in_code_run {
            if wrote_any && (!out.ends_with('\n') || prev_selected_line.is_some()) {
                out.push('\n');
            }
            out.push_str(line_text.as_str());
            prev_selected_line = Some(line_index);
            wrote_any = true;
            continue;
        }

        // Prose path:
        // - If this line is a soft-wrap continuation of the previous selected line, insert the
        //   recorded joiner (often spaces) instead of a newline.
        // - Otherwise, insert a newline to preserve hard breaks.
        if wrote_any {
            let joiner = joiner_before.get(line_index).cloned().unwrap_or(None);
            if prev_selected_line == Some(line_index.saturating_sub(1))
                && let Some(joiner) = joiner
            {
                out.push_str(joiner.as_str());
            } else {
                out.push('\n');
            }
        }

        out.push_str(line_text.as_str());
        prev_selected_line = Some(line_index);
        wrote_any = true;
    }

    if in_code_run {
        out.push('\n');
        out.push_str("```");
    }

    (!out.is_empty()).then_some(out)
}

/// Order two selection endpoints into `(start, end)` in transcript order.
///
/// Dragging can produce reversed endpoints; callers typically want a normalized range before
/// iterating visual lines.
fn order_points(
    a: TranscriptSelectionPoint,
    b: TranscriptSelectionPoint,
) -> (TranscriptSelectionPoint, TranscriptSelectionPoint) {
    if (b.line_index < a.line_index) || (b.line_index == a.line_index && b.column < a.column) {
        (b, a)
    } else {
        (a, b)
    }
}

/// Flatten a styled `Line` into its plain text content.
///
/// This is used for cursor/column arithmetic and for emitting plain-text code lines.
fn line_to_flat(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect::<String>()
}

/// Return the last non-space *display column* in `flat` (inclusive).
///
/// This is display-width-aware, so wide glyphs (e.g. CJK) advance by more than one column.
///
/// Rationale: transcript rendering often pads out to the viewport width; copy should avoid
/// including that right-margin whitespace.
fn last_non_space_col(flat: &str) -> Option<u16> {
    use unicode_width::UnicodeWidthChar;

    let mut col: u16 = 0;
    let mut last: Option<u16> = None;
    for ch in flat.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0) as u16;
        if ch != ' ' {
            let end = col.saturating_add(w.saturating_sub(1));
            last = Some(end);
        }
        col = col.saturating_add(w);
    }
    last
}

/// Map a display-column range to a UTF-8 byte range within `flat`.
///
/// The returned range is suitable for slicing `flat` and for slicing the original `Span` strings
/// (once translated into span-local offsets).
///
/// This walks Unicode scalar values and advances by display width so callers can slice based on the
/// same column semantics the selection model uses.
fn byte_range_for_cols(flat: &str, start_col: u16, end_col: u16) -> Option<std::ops::Range<usize>> {
    use unicode_width::UnicodeWidthChar;

    // We translate selection columns (display columns, not bytes) into a UTF-8 byte range. This is
    // intentionally Unicode-width aware: wide glyphs cover multiple columns but occupy one `char`
    // and several bytes.
    //
    // Strategy:
    // - Walk `flat` by `char_indices()` while tracking the current display column.
    // - The start byte is the first char whose rendered columns intersect `start_col`.
    // - The end byte is the end of the last char whose rendered columns intersect `end_col`.
    let mut col: u16 = 0;
    let mut start_byte: Option<usize> = None;
    let mut end_byte: Option<usize> = None;

    for (idx, ch) in flat.char_indices() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0) as u16;
        let end = col.saturating_add(w.saturating_sub(1));

        // Start is inclusive: select the first glyph whose right edge reaches the start column.
        if start_byte.is_none() && end >= start_col {
            start_byte = Some(idx);
        }

        // End is inclusive in column space; keep extending end byte while we're still at/before
        // `end_col`. This includes a wide glyph even if it starts before `end_col` but ends after.
        if col <= end_col {
            end_byte = Some(idx + ch.len_utf8());
        }

        col = col.saturating_add(w);
        if col > end_col && start_byte.is_some() {
            break;
        }
    }

    match (start_byte, end_byte) {
        (Some(s), Some(e)) if e >= s => Some(s..e),
        _ => None,
    }
}

/// Re-emit Markdown source markers (backticks) around inline-code spans within the visible
/// byte range of `flat`, char-boundary slicing `flat` rather than each span's content.
///
/// `flat` must be the concatenation of `line.spans[i].content` in order (i.e. what
/// [`line_to_flat`] returns) and `range` must be a UTF-8 char boundary range within it (which
/// [`byte_range_for_cols`] guarantees by walking `char_indices()`). Under those invariants every
/// `&flat[visible_start..visible_end]` slice below is on a char boundary and we never construct
/// clipboard bytes from a per-span byte cut — eliminating the CJK-mojibake failure mode.
fn line_to_markdown_in_range(
    line: &Line<'_>,
    flat: &str,
    range: std::ops::Range<usize>,
) -> String {
    let mut out = String::with_capacity(range.len());
    let mut acc = 0usize;
    let mut in_code = false;
    for span in &line.spans {
        let span_start = acc;
        let span_end = acc + span.content.len();
        acc = span_end;
        if span_end <= range.start {
            continue;
        }
        if span_start >= range.end {
            break;
        }
        let visible_start = range.start.max(span_start);
        let visible_end = range.end.min(span_end);
        let is_code = span_is_inline_code(span);
        if is_code != in_code {
            out.push('`');
            in_code = is_code;
        }
        out.push_str(&flat[visible_start..visible_end]);
    }
    if in_code {
        out.push('`');
    }
    out
}

/// Whether a span should be treated as "inline code" when reconstructing Markdown.
///
/// TUI2 renders inline code using a cyan foreground. Links also use cyan, but are underlined, so we
/// exclude underlined cyan spans to avoid wrapping links in backticks.
fn span_is_inline_code(span: &Span<'_>) -> bool {
    use ratatui::style::Color;

    span.style.fg == Some(Color::Cyan)
        && !span
            .style
            .add_modifier
            .contains(ratatui::style::Modifier::UNDERLINED)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;
    use ratatui::style::Color;
    use ratatui::style::Style;
    use ratatui::style::Stylize;

    #[test]
    fn selection_to_copy_text_returns_none_for_zero_content_width() {
        let lines = vec![Line::from("• Hello")];
        let joiner_before = vec![None];
        let start = TranscriptSelectionPoint {
            line_index: 0,
            column: 0,
        };
        let end = TranscriptSelectionPoint {
            line_index: 0,
            column: 1,
        };

        assert_eq!(
            selection_to_copy_text(
                &lines,
                &joiner_before,
                start,
                end,
                0,
                lines.len(),
                TRANSCRIPT_GUTTER_COLS,
            ),
            None
        );
    }

    #[test]
    fn selection_to_copy_text_returns_none_for_empty_selection_point() {
        let lines = vec![Line::from("• Hello")];
        let joiner_before = vec![None];
        let pt = TranscriptSelectionPoint {
            line_index: 0,
            column: 0,
        };

        assert_eq!(
            selection_to_copy_text(&lines, &joiner_before, pt, pt, 0, lines.len(), 20),
            None
        );
    }

    #[test]
    fn selection_to_copy_text_orders_reversed_endpoints() {
        let lines = vec![Line::from("• Hello world")];
        let joiner_before = vec![None];

        let start = TranscriptSelectionPoint {
            line_index: 0,
            column: 10,
        };
        let end = TranscriptSelectionPoint {
            line_index: 0,
            column: 6,
        };

        let out = selection_to_copy_text(&lines, &joiner_before, start, end, 0, 1, 80)
            .expect("expected text");

        assert_eq!(out, "world");
    }

    #[test]
    fn copy_selection_soft_wrap_joins_without_newline() {
        let lines = vec![Line::from("• Hello"), Line::from("  world")];
        let joiner_before = vec![None, Some(" ".to_string())];
        let start = TranscriptSelectionPoint {
            line_index: 0,
            column: 0,
        };
        let end = TranscriptSelectionPoint {
            line_index: 1,
            column: 100,
        };

        let out = selection_to_copy_text(&lines, &joiner_before, start, end, 0, lines.len(), 20)
            .expect("expected text");

        assert_eq!(out, "Hello world");
    }

    #[test]
    fn copy_selection_wraps_inline_code_in_backticks() {
        let lines = vec![Line::from(vec![
            "• ".into(),
            "Use ".into(),
            ratatui::text::Span::from("foo()").style(Style::new().fg(Color::Cyan)),
            " now".into(),
        ])];
        let joiner_before = vec![None];
        let start = TranscriptSelectionPoint {
            line_index: 0,
            column: 0,
        };
        let end = TranscriptSelectionPoint {
            line_index: 0,
            column: 100,
        };

        let out = selection_to_copy_text(&lines, &joiner_before, start, end, 0, 1, 80)
            .expect("expected text");

        assert_eq!(out, "Use `foo()` now");
    }

    #[test]
    fn selection_to_copy_text_for_cells_reconstructs_full_code_line_beyond_viewport() {
        #[derive(Debug)]
        struct FakeCell {
            lines: Vec<Line<'static>>,
            joiner_before: Vec<Option<String>>,
        }

        impl HistoryCell for FakeCell {
            fn display_lines(&self, _width: u16) -> Vec<Line<'static>> {
                self.lines.clone()
            }

            fn transcript_lines_with_joiners(
                &self,
                _width: u16,
            ) -> crate::history_cell::TranscriptLinesWithJoiners {
                crate::history_cell::TranscriptLinesWithJoiners {
                    lines: self.lines.clone(),
                    joiner_before: self.joiner_before.clone(),
                }
            }
        }

        let style = Style::new().fg(Color::Cyan);
        let cell = FakeCell {
            lines: vec![Line::from("•     0123456789ABCDEFGHIJ").style(style)],
            joiner_before: vec![None],
        };
        let cells: Vec<std::sync::Arc<dyn HistoryCell>> = vec![std::sync::Arc::new(cell)];

        let width: u16 = 12;
        let max_x = width.saturating_sub(1);
        let viewport_edge_col = max_x.saturating_sub(TRANSCRIPT_GUTTER_COLS);

        let selection = TranscriptSelection {
            anchor: Some(TranscriptSelectionPoint::new(0, 0)),
            head: Some(TranscriptSelectionPoint::new(0, viewport_edge_col)),
        };

        let out =
            selection_to_copy_text_for_cells(&cells, selection, width).expect("expected text");
        assert_eq!(out, "```\n    0123456789ABCDEFGHIJ\n```");
    }

    #[test]
    fn order_points_orders_by_line_then_column() {
        let a = TranscriptSelectionPoint::new(2, 5);
        let b = TranscriptSelectionPoint::new(1, 10);
        assert_eq!(order_points(a, b), (b, a));

        let a = TranscriptSelectionPoint::new(1, 5);
        let b = TranscriptSelectionPoint::new(1, 10);
        assert_eq!(order_points(a, b), (a, b));
    }

    #[test]
    fn line_to_flat_concatenates_spans() {
        let line = Line::from(vec!["a".into(), "b".into(), "c".into()]);
        assert_eq!(line_to_flat(&line), "abc");
    }

    #[test]
    fn last_non_space_col_counts_display_width() {
        // "コ" is width 2, so "コX" occupies columns 0..=2.
        assert_eq!(last_non_space_col("コX"), Some(2));
        assert_eq!(last_non_space_col("a  "), Some(0));
        assert_eq!(last_non_space_col("   "), None);
    }

    #[test]
    fn byte_range_for_cols_maps_columns_to_utf8_bytes() {
        let flat = "abcd";
        let range = byte_range_for_cols(flat, 1, 2).expect("range");
        assert_eq!(&flat[range], "bc");

        let flat = "コX";
        let range = byte_range_for_cols(flat, 0, 2).expect("range");
        assert_eq!(&flat[range], "コX");
    }

    #[test]
    fn span_is_inline_code_excludes_underlined_cyan() {
        let inline_code = Span::from("x").style(Style::new().fg(Color::Cyan));
        assert!(span_is_inline_code(&inline_code));

        let link_like = Span::from("x").style(Style::new().fg(Color::Cyan).underlined());
        assert!(!span_is_inline_code(&link_like));

        let other = Span::from("x").style(Style::new().fg(Color::Green));
        assert!(!span_is_inline_code(&other));
    }

    #[test]
    fn copy_selection_preserves_wide_glyphs() {
        let lines = vec![Line::from("• コX")];
        let joiner_before = vec![None];

        let start = TranscriptSelectionPoint {
            line_index: 0,
            column: 0,
        };
        let end = TranscriptSelectionPoint {
            line_index: 0,
            column: 2,
        };

        let out = selection_to_copy_text(&lines, &joiner_before, start, end, 0, 1, 80)
            .expect("expected text");

        assert_eq!(out, "コX");
    }

    #[test]
    fn copy_selection_wraps_code_block_in_fences_and_preserves_indent() {
        let style = Style::new().fg(Color::Cyan);
        let lines = vec![
            Line::from("•     fn main() {}").style(style),
            Line::from("      println!(\"hi\");").style(style),
        ];
        let joiner_before = vec![None, None];
        let start = TranscriptSelectionPoint {
            line_index: 0,
            column: 0,
        };
        let end = TranscriptSelectionPoint {
            line_index: 1,
            column: 100,
        };

        let out = selection_to_copy_text(&lines, &joiner_before, start, end, 0, lines.len(), 80)
            .expect("expected text");

        assert_eq!(out, "```\n    fn main() {}\n    println!(\"hi\");\n```");
    }

    #[test]
    fn copy_selection_code_block_end_col_at_viewport_edge_copies_full_line() {
        let style = Style::new().fg(Color::Cyan);
        let lines = vec![Line::from("•     0123456789ABCDEFGHIJ").style(style)];
        let joiner_before = vec![None];

        let width: u16 = 12;
        let max_x = width.saturating_sub(1);
        let viewport_edge_col = max_x.saturating_sub(TRANSCRIPT_GUTTER_COLS);

        let start = TranscriptSelectionPoint {
            line_index: 0,
            column: 0,
        };
        let end = TranscriptSelectionPoint {
            line_index: 0,
            column: viewport_edge_col,
        };

        let out = selection_to_copy_text(&lines, &joiner_before, start, end, 0, 1, width)
            .expect("expected text");

        assert_eq!(out, "```\n    0123456789ABCDEFGHIJ\n```");
    }

    #[test]
    fn copy_selection_code_block_end_col_before_viewport_edge_copies_partial_line() {
        let style = Style::new().fg(Color::Cyan);
        let lines = vec![Line::from("•     0123456789ABCDEFGHIJ").style(style)];
        let joiner_before = vec![None];

        let width: u16 = 12;

        let start = TranscriptSelectionPoint {
            line_index: 0,
            column: 0,
        };
        let end = TranscriptSelectionPoint {
            line_index: 0,
            column: 7,
        };

        let out = selection_to_copy_text(&lines, &joiner_before, start, end, 0, 1, width)
            .expect("expected text");

        assert_eq!(out, "```\n    0123\n```");
    }

    #[test]
    fn copy_selection_preserves_cjk_across_soft_wrap() {
        // Two wrapped visual lines for one logical CJK sentence:
        //   "• 我建议"
        //   "  这样做"
        // The wrap boundary has no whitespace, so the joiner is the empty string,
        // and copy must re-join without inserting any separator.
        let lines = vec![
            Line::from(vec!["• ".into(), "我建议".into()]),
            Line::from(vec!["  ".into(), "这样做".into()]),
        ];
        let joiner_before = vec![None, Some(String::new())];
        let out = selection_to_copy_text(
            &lines,
            &joiner_before,
            TranscriptSelectionPoint::new(0, 0),
            TranscriptSelectionPoint::new(1, 100),
            0,
            lines.len(),
            20,
        )
        .expect("expected text");
        assert_eq!(out, "我建议这样做");
    }

    #[test]
    fn copy_selection_preserves_cjk_partial_start_and_end() {
        // Partial selection that starts mid-glyph on line 0 and ends mid-glyph on
        // line 1. Wide-glyph inclusion semantics (include the glyph if either edge
        // intersects it) must still produce valid UTF-8.
        let lines = vec![
            Line::from(vec!["• ".into(), "我建议".into()]),
            Line::from(vec!["  ".into(), "这样做".into()]),
        ];
        let joiner_before = vec![None, Some(String::new())];
        let out = selection_to_copy_text(
            &lines,
            &joiner_before,
            TranscriptSelectionPoint::new(0, 3), // right half of "建" (content col 3)
            TranscriptSelectionPoint::new(1, 0), // left half of "这" (content col 0)
            0,
            lines.len(),
            20,
        )
        .expect("expected text");
        assert_eq!(out, "建议这");
    }

    #[test]
    fn copy_selection_for_cells_handles_long_wrapped_cjk_message() {
        // Drives the real entry point used by App::copy_transcript_selection.
        // A single AgentMessageCell whose message wraps to many visual lines
        // because each CJK char is 2 cols and the viewport width is 20.
        use crate::history_cell::AgentMessageCell;
        use std::sync::Arc;

        let body = "我建议你做这件事情来解决问题".repeat(8); // long
        let cell = AgentMessageCell::new(vec![Line::from(body.clone())], true);
        let cells: Vec<Arc<dyn HistoryCell>> = vec![Arc::new(cell)];

        let width: u16 = 20;
        // Build the wrapped transcript so we know the last visual line index.
        let transcript = crate::transcript_render::build_wrapped_transcript_lines(&cells, width);
        let last = transcript.lines.len().saturating_sub(1);

        let selection = TranscriptSelection {
            anchor: Some(TranscriptSelectionPoint::new(0, 0)),
            head: Some(TranscriptSelectionPoint::new(last, u16::MAX)),
        };
        let out =
            selection_to_copy_text_for_cells(&cells, selection, width).expect("expected text");

        // Critical assertions:
        // 1. The copied string contains no replacement chars.
        assert!(!out.contains('\u{FFFD}'));
        // 2. No "double UTF-8" mojibake: the U+00C2 / U+00C3 lead bytes that
        //    would appear if UTF-8 bytes were re-encoded through Latin-1 must
        //    not be present in a CJK-only message.
        assert!(!out.contains('\u{00C2}'));
        assert!(!out.contains('\u{00C3}'));
        // 3. Round-trip: stripping the soft-wrap newlines/joiners yields the
        //    original message (no characters lost or added). Soft-wrapped
        //    CJK uses empty joiners, so the rejoined text equals the source.
        assert_eq!(out.replace('\n', ""), body);
    }
}
