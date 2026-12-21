//! GFM table layout: proportional column shrinking, Unicode-width wrapping,
//! alignment, and hairline box-drawing borders.

use pulldown_cmark::Alignment;
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use unicode_segmentation::UnicodeSegmentation as _;
use unicode_width::UnicodeWidthStr;

use crate::view::text::{Ink, clip_spans, push_text, width_of, wrap_spans};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Bounds {
    Padded,
    Compact,
    Stacked,
}

fn clipped_line(spans: &[Span<'static>], width: usize) -> Line<'static> {
    Line::from(clip_spans(spans, width))
}

fn normalized_cells(cell: Option<&Vec<Span<'static>>>) -> Vec<Span<'static>> {
    cell.cloned().unwrap_or_default()
}

fn fit_row(row: &[Vec<Span<'static>>], columns: usize) -> Vec<Vec<Span<'static>>> {
    (0..columns)
        .map(|index| normalized_cells(row.get(index)))
        .collect()
}

fn natural_widths(
    header: &[Vec<Span<'static>>],
    rows: &[Vec<Vec<Span<'static>>>],
    columns: usize,
) -> Vec<usize> {
    let mut widths = vec![1_usize; columns];
    for (index, cell) in header.iter().enumerate().take(columns) {
        widths[index] = widths[index].max(width_of(cell));
    }
    for row in rows {
        for (index, cell) in row.iter().enumerate().take(columns) {
            widths[index] = widths[index].max(width_of(cell));
        }
    }
    widths
}

fn minimum_widths(
    header: &[Vec<Span<'static>>],
    rows: &[Vec<Vec<Span<'static>>>],
    columns: usize,
) -> Vec<usize> {
    let cell_min = |cell: &[Span<'static>]| {
        cell.iter()
            .flat_map(|span| span.content.graphemes(true))
            .map(UnicodeWidthStr::width)
            .max()
            .unwrap_or(1)
            .clamp(1, 2)
    };
    let mut minimums = vec![1_usize; columns];
    for (index, cell) in header.iter().enumerate().take(columns) {
        minimums[index] = minimums[index].max(cell_min(cell));
    }
    for row in rows {
        for (index, cell) in row.iter().enumerate().take(columns) {
            minimums[index] = minimums[index].max(cell_min(cell));
        }
    }
    minimums
}

/// Shrinks column widths proportionally to fit `available` cells while
/// keeping every column at least one cell wide.
#[cfg(test)]
fn shrink_widths(natural: &[usize], available: usize) -> Vec<usize> {
    let minimums = vec![1_usize; natural.len()];
    shrink_widths_with_minimums(natural, &minimums, available)
}

#[expect(
    clippy::too_many_lines,
    reason = "width allocation keeps minimums, proportional shares, remainders, and clamps together"
)]
fn shrink_widths_with_minimums(
    natural: &[usize],
    minimums: &[usize],
    available: usize,
) -> Vec<usize> {
    let count = natural.len();
    if count == 0 || available == 0 {
        return vec![0; count];
    }
    let natural: Vec<usize> = natural.iter().map(|width| (*width).max(1)).collect();
    let total: usize = natural.iter().sum();
    if total <= available {
        return natural;
    }
    let ones = vec![1_usize; count];
    let minimums: Vec<usize> = if minimums.len() == count {
        minimums.iter().map(|width| (*width).max(1)).collect()
    } else {
        ones.clone()
    };
    let min_total: usize = minimums.iter().sum();
    let effective_minimums = if min_total <= available {
        minimums
    } else {
        ones
    };
    let min_total: usize = effective_minimums.iter().sum();
    let mut result = effective_minimums.clone();
    let weights: Vec<usize> = natural
        .iter()
        .zip(&effective_minimums)
        .map(|(width, minimum)| width.saturating_sub(*minimum))
        .collect();
    let weight_total: usize = weights.iter().sum();
    if weight_total == 0 {
        return result;
    }
    let extra = available.saturating_sub(min_total);
    let mut allocated = 0_usize;
    for (slot, weight) in result.iter_mut().zip(&weights) {
        let share = (weight.saturating_mul(extra)) / weight_total;
        *slot = slot.saturating_add(share);
        allocated = allocated.saturating_add(share);
    }
    let mut remaining = extra.saturating_sub(allocated);
    if remaining > 0 {
        let mut order: Vec<usize> = (0..count).collect();
        order.sort_by(|left, right| {
            let left_rem = (weights[*left].saturating_mul(extra)) % weight_total;
            let right_rem = (weights[*right].saturating_mul(extra)) % weight_total;
            right_rem
                .cmp(&left_rem)
                .then_with(|| weights[*right].cmp(&weights[*left]))
                .then_with(|| left.cmp(right))
        });
        for index in order {
            if remaining == 0 {
                break;
            }
            if result[index] < natural[index] {
                result[index] += 1;
                remaining -= 1;
            }
        }
    }
    for (width, natural) in result.iter_mut().zip(&natural) {
        *width = (*width).min(*natural).max(1);
    }
    result
}

#[expect(
    clippy::too_many_arguments,
    reason = "border drawing names the left, middle, and right corner glyphs explicitly"
)]
fn horizontal_border(
    widths: &[usize],
    pad: usize,
    left: &str,
    middle: &str,
    right: &str,
    ink: &Ink,
) -> Line<'static> {
    let style = Style::new().fg(ink.hairline);
    let mut spans = vec![Span::styled(left.to_owned(), style)];
    for (index, width) in widths.iter().enumerate() {
        let segment = width.saturating_add(pad.saturating_mul(2));
        push_text(&mut spans, &"─".repeat(segment), style);
        if index + 1 == widths.len() {
            push_text(&mut spans, right, style);
        } else {
            push_text(&mut spans, middle, style);
        }
    }
    Line::from(spans)
}

fn aligned_cell(spans: &[Span<'static>], width: usize, align: Alignment) -> Vec<Span<'static>> {
    let clipped = clip_spans(spans, width);
    let used = width_of(&clipped).min(width);
    let free = width.saturating_sub(used);
    let (left, right) = match align {
        Alignment::Right => (free, 0),
        Alignment::Center => (free / 2, free - free / 2),
        Alignment::None | Alignment::Left => (0, free),
    };
    let mut out = Vec::new();
    if left > 0 {
        push_text(&mut out, &" ".repeat(left), Style::default());
    }
    out.extend(clipped);
    if right > 0 {
        push_text(&mut out, &" ".repeat(right), Style::default());
    }
    out
}

fn header_row(
    widths: &[usize],
    header: &[Vec<Span<'static>>],
    alignments: &[Alignment],
    pad: usize,
    ink: &Ink,
) -> Vec<Line<'static>> {
    let border = Style::new().fg(ink.hairline);
    let wrapped: Vec<Vec<Vec<Span<'static>>>> = header
        .iter()
        .zip(widths)
        .map(|(cell, width)| {
            let bold = cell
                .iter()
                .cloned()
                .map(|mut span| {
                    span.style = span.style.add_modifier(Modifier::BOLD);
                    span
                })
                .collect::<Vec<_>>();
            wrap_spans(&bold, *width)
        })
        .collect();
    let height = wrapped.iter().map(Vec::len).max().unwrap_or(1).max(1);
    let padding = " ".repeat(pad);
    let mut lines = Vec::with_capacity(height);
    for row_line in 0..height {
        let mut spans = Vec::new();
        push_text(&mut spans, "│", border);
        for column in 0..widths.len() {
            push_text(&mut spans, &padding, Style::default());
            let cell_line = wrapped[column]
                .get(row_line)
                .map_or_else(Vec::new, Clone::clone);
            spans.extend(aligned_cell(&cell_line, widths[column], alignments[column]));
            push_text(&mut spans, &padding, Style::default());
            push_text(&mut spans, "│", border);
        }
        lines.push(Line::from(spans));
    }
    lines
}

fn body_rows(
    widths: &[usize],
    rows: &[Vec<Vec<Span<'static>>>],
    alignments: &[Alignment],
    pad: usize,
    ink: &Ink,
) -> Vec<Line<'static>> {
    let border = Style::new().fg(ink.hairline);
    let padding = " ".repeat(pad);
    let mut lines = Vec::new();
    for row in rows {
        let wrapped: Vec<Vec<Vec<Span<'static>>>> = row
            .iter()
            .zip(widths)
            .map(|(cell, width)| wrap_spans(cell, *width))
            .collect();
        let height = wrapped.iter().map(Vec::len).max().unwrap_or(1).max(1);
        for row_line in 0..height {
            let mut spans = Vec::new();
            push_text(&mut spans, "│", border);
            for column in 0..widths.len() {
                push_text(&mut spans, &padding, Style::default());
                let cell_line = wrapped[column]
                    .get(row_line)
                    .map_or_else(Vec::new, Clone::clone);
                spans.extend(aligned_cell(&cell_line, widths[column], alignments[column]));
                push_text(&mut spans, &padding, Style::default());
                push_text(&mut spans, "│", border);
            }
            lines.push(Line::from(spans));
        }
    }
    lines
}

fn stacked_table(
    header: &[Vec<Span<'static>>],
    rows: &[Vec<Vec<Span<'static>>>],
    width: usize,
    ink: &Ink,
) -> Vec<Line<'static>> {
    let border = Style::new().fg(ink.hairline);
    let mut lines = Vec::new();
    let mut render_row = |cells: &[Vec<Span<'static>>], bold: bool| {
        if cells.is_empty() {
            return;
        }
        let mut spans = Vec::new();
        for (index, cell) in cells.iter().enumerate() {
            if index > 0 {
                push_text(&mut spans, " │ ", border);
            }
            for span in cell {
                let mut span = span.clone();
                if bold {
                    span.style = span.style.add_modifier(Modifier::BOLD);
                }
                spans.push(span);
            }
        }
        let wrapped = wrap_spans(&spans, width);
        lines.extend(wrapped.into_iter().map(|spans| clipped_line(&spans, width)));
    };
    render_row(header, true);
    for row in rows {
        render_row(row, false);
    }
    lines
}

/// Renders a table using the available width.
pub(super) fn render(
    alignments: &[Alignment],
    header: &[Vec<Span<'static>>],
    rows: &[Vec<Vec<Span<'static>>>],
    width: usize,
    ink: &Ink,
) -> Vec<Line<'static>> {
    if width == 0 {
        return Vec::new();
    }
    let columns = alignments
        .len()
        .max(header.len())
        .max(rows.iter().map(Vec::len).max().unwrap_or_default());
    if columns == 0 {
        return Vec::new();
    }
    let aligns: Vec<Alignment> = (0..columns)
        .map(|index| alignments.get(index).copied().unwrap_or(Alignment::None))
        .collect();
    let header = fit_row(header, columns);
    let rows: Vec<Vec<Vec<Span<'static>>>> = rows.iter().map(|row| fit_row(row, columns)).collect();
    let padded_overhead = columns.saturating_mul(3).saturating_add(1);
    let compact_overhead = columns.saturating_add(1);
    let minimums = minimum_widths(&header, &rows, columns);
    let needed: usize = minimums.iter().sum();
    let bounds = if width >= padded_overhead.saturating_add(needed) {
        Bounds::Padded
    } else if width >= compact_overhead.saturating_add(columns) {
        Bounds::Compact
    } else {
        Bounds::Stacked
    };
    if bounds == Bounds::Stacked {
        return stacked_table(&header, &rows, width, ink);
    }
    let pad = usize::from(bounds == Bounds::Padded);
    let overhead = if pad == 1 {
        padded_overhead
    } else {
        compact_overhead
    };
    let available = width.saturating_sub(overhead);
    let natural = natural_widths(&header, &rows, columns);
    let widths = shrink_widths_with_minimums(&natural, &minimums, available);
    let mut lines = Vec::new();
    lines.push(horizontal_border(&widths, pad, "┌", "┬", "┐", ink));
    lines.extend(header_row(&widths, &header, &aligns, pad, ink));
    lines.push(horizontal_border(&widths, pad, "├", "┼", "┤", ink));
    lines.extend(body_rows(&widths, &rows, &aligns, pad, ink));
    lines.push(horizontal_border(&widths, pad, "└", "┴", "┘", ink));
    lines
        .into_iter()
        .map(|line| {
            let clipped = clip_spans(&line.spans, width);
            Line::from(clipped).style(line.style)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::shrink_widths;

    #[test]
    fn proportional_shrink_keeps_equal_widths_and_never_overflows() {
        assert_eq!(shrink_widths(&[20, 10, 5], 21), vec![12, 6, 3]);
        let shrunk = shrink_widths(&[100, 1, 1], 12);
        assert_eq!(shrunk.iter().sum::<usize>(), 12);
        assert_eq!(shrunk[1..], [1, 1]);
        assert_eq!(shrunk[0], 10);
        let tiny = shrink_widths(&[4, 4, 4], 3);
        assert_eq!(tiny, vec![1, 1, 1]);
        assert_eq!(shrink_widths(&[1, 1], 10), vec![1, 1]);
    }
}
