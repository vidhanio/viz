//! Centered file and attachment preview modal (with syntax highlighting, line
//! numbers, `#Lstart-Lend` accent highlight + auto-scroll, and zoomable image
//! lightbox for images), plus `file://` link parsing.

use rune::{Color, El, ScrollSpec, Tx, col, el, icon, rich, row, text};
use rune_kit_core::{IconButtonVariant, ScrollBar, ScrollBarStyle};

use crate::{
    app::Desktop,
    motion,
    state::{SessionId, Ticket, relative_path, split_path},
    theme::{
        HAIRLINE, ICON, ICON_MD, ICON_SMALL, RADIUS_CARD, RADIUS_SM, S2, S4, S6, S8, S12, S16,
        Size, Theme,
    },
    ui,
};

/// Key of the code preview's vertical scroll viewport.
pub const PREVIEW_SCROLL_KEY: &str = "file-preview-scroll";
/// Maximum width of the code preview modal sheet (points).
const MODAL_MAX_W: f32 = 880.0;
/// Maximum height of the code preview modal sheet (points).
const MODAL_MAX_H: f32 = 720.0;

pub use viz_client::links::{line_range, parse_file_link, path_to_file_url};
use viz_client::protocol::FileRoot;

/// Active file or attachment preview overlay state.
#[derive(Debug, Clone)]
pub struct FilePreview {
    /// Monotonic request serial used to ignore stale responses.
    pub request: Ticket,
    /// Display path or attachment filename.
    pub path: String,
    /// Optional 1-based inclusive line range (`start..=end`) highlighted and
    /// scrolled into view.
    pub lines: Option<(usize, usize)>,
    /// Workspace source for paging and file actions.
    pub source: Option<PreviewFile>,
    /// Loaded content or pending/error status.
    pub body: FilePreviewBody,
}

/// File location and connection that supplied the preview.
#[derive(Debug, Clone)]
pub struct PreviewFile {
    pub root: Option<FileRoot>,
    pub session: SessionId,
    pub local: bool,
}

/// A bounded set of highlighted lines and the virtual document extent.
#[derive(Debug, Clone)]
pub struct PreviewLines {
    pub start: usize,
    pub rows: Vec<PreviewLine>,
    pub count: usize,
    pub pending: bool,
    pub visible_while_pending: Option<std::ops::Range<usize>>,
}

/// Text and syntax spans for one line of the loaded window.
#[derive(Debug, Clone)]
pub struct PreviewLine {
    pub text: String,
    pub highlights: Vec<rune_kit_core::syntax::Highlight>,
}

impl PreviewLines {
    /// Tokenizes a received window and assigns theme-independent spans to
    /// lines.
    pub fn new(path: &str, text: &str, start: usize, count: usize) -> Self {
        let language = rune_kit_core::syntax::lang_for_path(path);
        let highlights = rune_kit_core::syntax::Highlighter::builtin().highlight(language, text);
        let mut highlights = highlights.iter().peekable();
        let mut offset = 0;
        let rows = text
            .split_terminator('\n')
            .map(|line| {
                let start = offset;
                offset += line.len() + 1;
                let text = line.strip_suffix('\r').unwrap_or(line);
                let end = start + text.len();
                let mut spans = Vec::new();
                while let Some((range, paint)) = highlights.peek() {
                    if range.start >= end {
                        break;
                    }
                    let low = range.start.max(start);
                    let high = range.end.min(end);
                    if low < high {
                        spans.push((low - start..high - start, *paint));
                    }
                    if range.end > end {
                        break;
                    }
                    highlights.next();
                }
                PreviewLine {
                    text: text.to_owned(),
                    highlights: spans,
                }
            })
            .collect();
        Self {
            start,
            rows,
            count,
            pending: false,
            visible_while_pending: None,
        }
    }

    /// Start of the next window needed to cover the visible rows.
    pub const fn next_start(&self, visible: &std::ops::Range<usize>) -> Option<usize> {
        let end = self.start + self.rows.len();
        if visible.start < self.start {
            Some(visible.start.saturating_sub(96))
        } else if visible.end > end && end < self.count {
            Some(if visible.start > self.start {
                visible.start
            } else {
                end
            })
        } else {
            None
        }
    }
}

/// Content state of [`FilePreview`].
#[derive(Debug, Clone)]
pub enum FilePreviewBody {
    /// Waiting for `files.read` or a content-channel download.
    Loading,
    /// UTF-8 text or source code.
    Text { lines: PreviewLines, size: u64 },
    /// Raster or vector image decoded into `ShellWidgets::preview_image`.
    Image { size: u64 },
    /// Full tool output or prompt parsed into ANSI-stripped display chunks.
    EntryText {
        text: String,
        chunks: Vec<super::ansi::AnsiChunk>,
    },
    /// Non-text binary file preview summary.
    Binary { mime: String, size: u64 },
    /// Error reading or decoding the file.
    Error(String),
}

impl FilePreviewBody {
    /// Parses ANSI escapes continuously and splits into UTF-8-safe display
    /// chunks so escape sequences are never cut across virtual row boundaries.
    pub fn entry_text(text: String) -> Self {
        let chunks = super::ansi::parse_ansi_chunks(&text, 2_048);
        Self::EntryText { text, chunks }
    }
}

/// Mounts the file or image preview modal into `layer` when open.
pub fn modal(
    desktop: &Desktop,
    window: [f32; 2],
    reduced: bool,
    theme: &'static Theme,
    layer: &mut Vec<El>,
) {
    let Some(preview) = &desktop.widgets.file_preview else {
        return;
    };
    let window_w = window[0].max(360.0);
    let window_h = window[1].max(320.0);
    let card_w = (window_w - 64.0).clamp(320.0, MODAL_MAX_W);
    let card_h = (window_h - 80.0).clamp(240.0, MODAL_MAX_H);
    let body_max_h = (card_h - 48.0).max(160.0);
    let body = match &preview.body {
        FilePreviewBody::Image { .. } => {
            mount_image_lightbox(desktop, preview, window, reduced, theme, layer);
            return;
        }
        FilePreviewBody::Loading => loading_body(theme),
        FilePreviewBody::Text { lines, .. } => code_body(preview, lines, body_max_h, theme),
        FilePreviewBody::EntryText { chunks, .. } => {
            entry_body(preview.request, chunks.len(), body_max_h, theme)
        }
        FilePreviewBody::Binary { mime, size } => binary_body(&preview.path, mime, *size, theme),
        FilePreviewBody::Error(message) => error_body(message, theme),
    };

    layer.push(
        rune_kit_core::scrim_tx("file-preview-scrim", |desktop: &mut Desktop, tx| {
            desktop.timeline_close_file_preview(Some(tx));
        })
        .fill(theme.scrim)
        .transition(motion::scrim()),
    );

    let sheet = ui::overlay_surface(
        col()
            .key(format!("file-preview-sheet-{}", preview.request.number()))
            .role("dialog")
            .label(format!("Preview {}", preview.path))
            .w(card_w)
            .max_h(card_h)
            .clip_rounded(RADIUS_CARD),
        RADIUS_CARD,
        theme,
    )
    .child(header(desktop, preview, theme))
    .child(ui::rule(theme))
    .child(body)
    .modal(true, |desktop: &mut Desktop| {
        desktop.timeline_close_file_preview(None);
    });

    let centered = col()
        .key("file-preview-center")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .center()
        .padding(S16)
        .child(sheet);
    layer.push(centered);
}

fn entry_body(request: Ticket, count: usize, max_h: f32, theme: &'static Theme) -> El {
    let body = motion::fold_container(col().key("entry-output-rows").w_full().padding(S12))
        .virtual_rows(
            count,
            220.0,
            |_: &Desktop, index| format!("output-{index}").into(),
            move |desktop: &Desktop, index| {
                if let Some(FilePreviewBody::EntryText { chunks, .. }) = desktop
                    .widgets
                    .file_preview
                    .as_ref()
                    .filter(|preview| preview.request == request)
                    .map(|preview| &preview.body)
                    && let Some(chunk) = chunks.get(index)
                {
                    let plain = chunk.text.strip_suffix('\n').unwrap_or(&chunk.text);
                    let spans = chunk.resolve_spans(plain.len(), theme);
                    return rich(plain, spans)
                        .font(theme.mono_small)
                        .color(theme.text)
                        .w_full()
                        .wrap_anywhere()
                        .selectable(true)
                        .selection_color(theme.kit.selection());
                }
                el()
            },
        )
        .virtual_rows_version((request, theme.kit.dark));
    col()
        .key(format!("entry-output-{}", request.number()))
        .w_full()
        .max_h(max_h)
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .child(body)
        .scroll_bar_styled(ScrollBarStyle::scroll_view(&theme.kit))
}

#[expect(
    clippy::too_many_arguments,
    reason = "the image lightbox threads its preview, viewport, and layer through one mount"
)]
fn mount_image_lightbox(
    desktop: &Desktop,
    preview: &FilePreview,
    window: [f32; 2],
    reduced: bool,
    theme: &Theme,
    layer: &mut Vec<El>,
) {
    let (natural, picture) = desktop
        .preview_image()
        .filter(|img| img.is_ready() && img.error().is_none())
        .map_or_else(
            || {
                (
                    [320.0, 240.0],
                    col()
                        .key("file-preview-img-loading")
                        .center()
                        .gap(S6)
                        .fill(theme.surface_raised)
                        .child(ui::spinner(theme))
                        .child(text(&preview.path).font(theme.ui).color(theme.muted)),
                )
            },
            |image| {
                (
                    ui::natural_size(image.size()),
                    el().key(format!("file-preview-img-{}", preview.request.number()))
                        .pixels(image.pixels()),
                )
            },
        );
    let action_overlay = file_action(desktop, preview, theme).map(|button| {
        ui::overlay_surface(
            row().pin(None, Some(S16), Some(S16), None).padding(S4),
            RADIUS_SM,
            theme,
        )
        .child(button)
    });
    ui::Lightbox {
        scrim_key: "file-preview-img-scrim",
        window,
        natural,
        picture,
        overlay: action_overlay,
        on_close: |desktop: &mut Desktop, tx| {
            desktop.timeline_close_file_preview(Some(tx));
        },
        reduced_motion: reduced,
    }
    .mount(desktop, theme, layer);
}

#[expect(
    clippy::too_many_lines,
    reason = "single preview sheet header bar with path, line badge, size, and actions"
)]
fn header(desktop: &Desktop, preview: &FilePreview, theme: &Theme) -> El {
    let rel = relative_path(&desktop.model, &preview.path);
    let (dir, name) = split_path(rel);
    let copy_key = format!("preview-copy-{}", preview.request.number());
    let copied = desktop.model.timeline.copied_key.as_deref() == Some(copy_key.as_str());
    let copy_path = preview.path.clone();
    let request = preview.request;
    let is_output = matches!(&preview.body, FilePreviewBody::EntryText { .. });

    let mut bar = row()
        .key("file-preview-header")
        .w_full()
        .px(S12)
        .py(S8)
        .gap(S8)
        .center_y()
        .fill(theme.surface)
        .child(
            icon(ui::file_icon(name), ICON_MD)
                .color(theme.muted)
                .a11y_hidden(),
        )
        .child(
            row()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(S6)
                .center_y()
                .child(
                    text(name)
                        .font(theme.ui_medium)
                        .color(theme.text_strong)
                        .shrink()
                        .min_w(0.0)
                        .truncate(),
                )
                .children((!dir.is_empty()).then(|| {
                    text(dir)
                        .font(theme.small)
                        .color(theme.faint)
                        .shrink()
                        .min_w(0.0)
                        .truncate()
                })),
        );

    if let Some((start, end)) = preview.lines {
        let label = if start == end {
            format!("L{start}")
        } else {
            format!("L{start}–L{end}")
        };
        bar = bar.child(
            row()
                .key("line-badge")
                .px(S6)
                .py(S2)
                .radius(RADIUS_SM)
                .fill(theme.chip_fill)
                .border(HAIRLINE, theme.hairline)
                .child(
                    text(label)
                        .font(theme.mono_micro)
                        .color(theme.text_secondary),
                ),
        );
    }

    if let Some(size) = match &preview.body {
        FilePreviewBody::Text { size, .. }
        | FilePreviewBody::Binary { size, .. }
        | FilePreviewBody::Image { size, .. } => Some(*size),
        FilePreviewBody::EntryText { text, .. } => Some(text.len() as u64),
        FilePreviewBody::Loading | FilePreviewBody::Error(_) => None,
    } {
        bar = bar.child(
            text(viz_transcript::present::format_bytes(size))
                .font(theme.mono_micro)
                .color(theme.faint),
        );
    }

    bar = bar.child(
        rune_kit_core::IconButton::new(if copied { &ui::CHECK } else { &ui::COPY })
            .help(if is_output {
                "Copy full text"
            } else {
                "Copy path"
            })
            .variant(IconButtonVariant::GhostMuted)
            .control_size(Size::Compact.kit())
            .on_press(move |desktop: &mut Desktop, tx: &mut Tx| {
                let source = if is_output {
                    match desktop
                        .widgets
                        .file_preview
                        .as_ref()
                        .filter(|pending| pending.request == request)
                        .map(|pending| &pending.body)
                    {
                        Some(FilePreviewBody::EntryText { text, .. }) => text.clone(),
                        _ => return,
                    }
                } else {
                    copy_path.clone()
                };
                desktop.timeline_copy_with_feedback(copy_key.clone(), source, tx);
            })
            .build(&theme.kit)
            .key("copy-path"),
    );

    bar = bar.children(file_action(desktop, preview, theme));

    bar.child(
        rune_kit_core::IconButton::new(&ui::CLOSE)
            .help("Close (Esc)")
            .variant(IconButtonVariant::GhostMuted)
            .control_size(Size::Compact.kit())
            .on_press(|desktop: &mut Desktop, tx: &mut Tx| {
                desktop.timeline_close_file_preview(Some(tx));
            })
            .build(&theme.kit)
            .key("close-preview"),
    )
}

fn file_action(desktop: &Desktop, preview: &FilePreview, theme: &Theme) -> Option<El> {
    let file = preview.source.as_ref()?;
    if !desktop.model.connected()
        || !desktop.model.core.is_current(file.session)
        || matches!(
            preview.body,
            FilePreviewBody::Loading | FilePreviewBody::Error(_)
        )
    {
        return None;
    }
    let local = file.local;
    let (glyph, label) = if local {
        (&ui::EXTERNAL_LINK, "Open local file")
    } else {
        (&ui::DOWNLOAD, "Download file")
    };
    let request = preview.request;
    Some(
        rune_kit_core::IconButton::new(glyph)
            .help(label)
            .variant(IconButtonVariant::GhostMuted)
            .control_size(Size::Compact.kit())
            .on_press(move |desktop: &mut Desktop, tx: &mut Tx| {
                if local {
                    desktop.timeline_open_local_file(request, tx);
                } else {
                    desktop.timeline_download_file(request, tx);
                }
            })
            .build(&theme.kit)
            .key("preview-file-action"),
    )
}

const LINE_HEIGHT: f32 = 20.0;

/// Reveals a 0-based line inside the preview viewport by its stable virtual
/// row key so wrapped lines above it do not throw off the jump offset.
pub fn scroll_to_line_tx(index: usize, tx: &mut Tx) {
    tx.scroll_center_in_instant(PREVIEW_SCROLL_KEY, format!("preview-line-{}", index + 1));
}

fn code_body(preview: &FilePreview, lines: &PreviewLines, max_h: f32, theme: &'static Theme) -> El {
    let request = preview.request;
    let range = preview.lines;
    let digits = lines.count.to_string().len().max(3);
    #[expect(clippy::cast_precision_loss, reason = "gutter digit count is tiny")]
    let gutter = (digits as f32).mul_add(7.5, 16.0);
    let rows = motion::fold_container(col().key("preview-lines").w_full())
        .virtual_rows(
            lines.count,
            LINE_HEIGHT,
            |_: &Desktop, index| format!("preview-line-{}", index + 1).into(),
            move |desktop: &Desktop, index| {
                code_line(desktop, request, index, range, gutter, theme)
            },
        )
        .virtual_rows_version((
            request,
            lines.start,
            lines.rows.len(),
            digits,
            theme.kit.dark,
        ))
        .on_visible_rows(move |desktop: &mut Desktop, rows| {
            let Some(preview) = desktop.widgets.file_preview.as_ref() else {
                return false;
            };
            if preview.request == request
                && preview.source.is_some()
                && let FilePreviewBody::Text { lines, .. } = &preview.body
                && (lines.pending || lines.next_start(&rows).is_some())
            {
                desktop.timeline_file_preview_visible(request, rows);
            }
            false
        });
    col()
        .key(PREVIEW_SCROLL_KEY)
        .w_full()
        .max_h(max_h)
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .child(rows)
        .scroll_bar_styled(ScrollBarStyle::scroll_view(&theme.kit))
}

#[expect(
    clippy::too_many_arguments,
    reason = "one code line composes its gutter, selection, and syntax spans"
)]
fn code_line(
    desktop: &Desktop,
    request: Ticket,
    index: usize,
    range: Option<(usize, usize)>,
    gutter: f32,
    theme: &Theme,
) -> El {
    let line_no = index + 1;
    let selected = range.is_some_and(|(start, end)| (start..=end).contains(&line_no));
    let line = desktop
        .widgets
        .file_preview
        .as_ref()
        .filter(|preview| preview.request == request)
        .and_then(|preview| match &preview.body {
            FilePreviewBody::Text { lines, .. } => lines.rows.get(index.checked_sub(lines.start)?),
            FilePreviewBody::Loading
            | FilePreviewBody::Image { .. }
            | FilePreviewBody::EntryText { .. }
            | FilePreviewBody::Binary { .. }
            | FilePreviewBody::Error(_) => None,
        });
    row()
        .w_full()
        .min_h(LINE_HEIGHT)
        .pr(S12)
        .gap(S8)
        .items_stretch()
        .fill(if selected {
            theme.accent.alpha(if theme.kit.dark { 0.15 } else { 0.10 })
        } else {
            Color::TRANSPARENT
        })
        .child(el().w(S2).fill(if selected {
            theme.accent
        } else {
            Color::TRANSPARENT
        }))
        .child(
            row().w(gutter).justify_end().pr(S4).a11y_hidden().child(
                text(line_no.to_string())
                    .py(2.0)
                    .font(theme.mono_micro)
                    .color(if selected {
                        theme.accent_text
                    } else {
                        theme.faint
                    }),
            ),
        )
        .children(line.map(|line| {
            rich(&line.text, theme.highlight.spans(&line.highlights, 0))
                .font(theme.mono_small)
                .py(2.0)
                .color(theme.text)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .wrap_anywhere()
                .selectable(true)
                .selection_color(theme.kit.selection())
        }))
}

fn loading_body(theme: &Theme) -> El {
    row()
        .key("file-preview-loading")
        .w_full()
        .h(180.0)
        .center()
        .gap(S8)
        .child(ui::spinner(theme))
        .child(text("Loading file…").font(theme.ui).color(theme.muted))
}

fn binary_body(path: &str, mime: &str, size: u64, theme: &Theme) -> El {
    let size_text = viz_transcript::present::format_bytes(size);
    col()
        .key("file-preview-binary")
        .w_full()
        .py(36.0)
        .px(S16)
        .center()
        .gap(S8)
        .child(
            icon(ui::file_icon(path), ICON + S8)
                .color(theme.muted)
                .a11y_hidden(),
        )
        .child(
            text("Binary file preview unavailable")
                .font(theme.ui_medium)
                .color(theme.text),
        )
        .child(
            text(format!("{mime} · {size_text}"))
                .font(theme.small)
                .color(theme.faint),
        )
}

fn error_body(message: &str, theme: &Theme) -> El {
    col()
        .key("file-preview-error")
        .w_full()
        .py(36.0)
        .px(S16)
        .center()
        .gap(S8)
        .child(
            icon(&ui::TRIANGLE_ALERT, ICON + S4)
                .color(theme.danger)
                .a11y_hidden(),
        )
        .child(
            text("Couldn’t preview file")
                .font(theme.ui_medium)
                .color(theme.text),
        )
        .child(
            text(message)
                .font(theme.small)
                .color(theme.muted)
                .wrap()
                .max_w(480.0),
        )
}

/// Renders a subtle inline preview icon cue on clickable non-expandable file
/// tool rows (like `Read File`).
pub fn row_preview_cue(theme: &Theme) -> El {
    row()
        .key("preview-cue")
        .px(S4)
        .py(S2)
        .radius(RADIUS_SM)
        .group_opacity(0.0, 1.0)
        .a11y_hidden()
        .child(icon(&ui::EXTERNAL_LINK, ICON_SMALL).color(theme.faint))
}
