//! Timeline viewport painting, viewport attachment demand, and pending
//! search-hit scroll focusing.

use std::collections::BTreeSet;

use ratatui::{
    Frame,
    layout::Rect,
    style::{Style, Stylize as _},
    text::{Line, Span},
    widgets::Block,
};
use viz_app::{FleetState, ThreadKey};

use super::{Build, INDENT, SPINNER, VisualRow};
use crate::{
    App, Geometry,
    images::Images,
    view::text::{Ink, clip_spans},
};

fn image_fallback_line(name: &str, width: usize, ink: &Ink) -> Line<'static> {
    let chip = Span::styled(
        format!(" {name} "),
        Style::new().bg(ink.chip_fill).fg(ink.text_secondary),
    );
    Line::from(clip_spans(&[chip], width))
}

/// Swaps the spinner placeholder for the current animation frame.
fn animated(spans: &[Span<'static>], frame: usize) -> Line<'static> {
    spans
        .iter()
        .map(|span| {
            if span.content == SPINNER {
                Span::styled(crate::view::spinner(frame), span.style)
            } else {
                span.clone()
            }
        })
        .collect::<Vec<_>>()
        .into()
}

impl App {
    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        clippy::excessive_nesting,
        reason = "timeline painting receives explicit frame, area, fleet, key, image cache, and geometry and maps rows to the scrolled viewport"
    )]
    pub(crate) fn timeline(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        fleet: &FleetState,
        key: Option<&ThreadKey>,
        images: &Images,
        geometry: &mut Geometry,
    ) {
        let expanded = key.and_then(|key| self.expanded.get(key));
        let build = Build {
            fleet,
            key,
            expanded,
            images,
            ink: &self.roles,
            width: usize::from(area.width),
        };
        let mut cache = self.view_cache.borrow_mut();
        let document = cache.get_or_build(&build, self.appearance);
        geometry.max_scroll = document
            .total_height
            .saturating_sub(usize::from(area.height));
        let mut effective_scroll = self.scroll;
        if let Some(active_key) = key
            && let Some(entry_id) = self.pending_focus_entry(active_key)
            && let Some((_, row)) = document
                .entry_rows
                .iter()
                .find(|(entry, _)| entry == entry_id)
        {
            let target_row = (*row).min(geometry.max_scroll);
            effective_scroll = geometry.max_scroll.saturating_sub(target_row);
            geometry.focus_scroll = Some(effective_scroll);
        }
        let offset = geometry.max_scroll.saturating_sub(effective_scroll);
        let viewport_height = usize::from(area.height);
        let viewport_end = offset.saturating_add(viewport_height);
        let mut visible_attachments = BTreeSet::new();
        for attachment in &document.attachments {
            if attachment.end > offset
                && attachment.start < viewport_end
                && visible_attachments.insert(attachment.key.clone())
            {
                geometry.visible_attachments.push(attachment.key.clone());
            }
        }
        let mut cursor = 0_usize;
        for row in &document.rows {
            let height = usize::from(row.height());
            let start = cursor;
            let end = start.saturating_add(height);
            cursor = end;
            if end <= offset || start >= viewport_end {
                continue;
            }
            let visible_start = start.max(offset);
            let visible_end = end.min(viewport_end);
            let visible_height = visible_end - visible_start;
            let Ok(screen_offset) = u16::try_from(visible_start - offset) else {
                continue;
            };
            let Ok(row_height) = u16::try_from(visible_height) else {
                continue;
            };
            let rect = Rect::new(
                area.x,
                area.y.saturating_add(screen_offset),
                area.width,
                row_height,
            );
            match row {
                VisualRow::Text { spans, background } => {
                    if let Some(background) = background {
                        frame.render_widget(Block::new().bg(*background), rect);
                    }
                    frame.render_widget(animated(spans, self.frame), rect);
                }
                VisualRow::Image { key, name, height } => {
                    let indent = u16::try_from(INDENT).unwrap_or_default().min(rect.width);
                    let rect = Rect {
                        x: rect.x + indent,
                        width: rect.width - indent,
                        ..rect
                    };
                    let full_height = usize::from(*height);
                    let full_visible =
                        start >= offset && start.saturating_add(full_height) <= viewport_end;
                    if full_visible
                        && let Some(asset) = images.attachment(key)
                        && let Some(protocol) = asset.protocol()
                    {
                        let size = protocol.size();
                        let fits = size.width > 0
                            && size.height > 0
                            && size.width <= rect.width
                            && size.height <= rect.height;
                        if fits {
                            frame.render_widget(
                                ratatui_image::Image::new(protocol).allow_clipping(true),
                                Rect::new(rect.x, rect.y, size.width, size.height),
                            );
                        } else {
                            frame.render_widget(
                                image_fallback_line(name, usize::from(rect.width), &self.roles),
                                Rect::new(rect.x, rect.y, rect.width, 1),
                            );
                        }
                    } else {
                        frame.render_widget(
                            image_fallback_line(name, usize::from(rect.width), &self.roles),
                            Rect::new(rect.x, rect.y, rect.width, 1),
                        );
                    }
                }
            }
        }
        for hit in &document.hits {
            if hit.end <= offset || hit.start >= offset.saturating_add(viewport_height) {
                continue;
            }
            let start = hit.start.max(offset);
            let end = hit.end.min(offset.saturating_add(viewport_height));
            let Ok(offset_rows) = u16::try_from(start - offset) else {
                continue;
            };
            let Ok(height) = u16::try_from(end - start) else {
                continue;
            };
            geometry.hits.push((
                Rect::new(
                    area.x,
                    area.y.saturating_add(offset_rows),
                    area.width,
                    height,
                ),
                hit.hit.clone(),
            ));
        }
    }
}
