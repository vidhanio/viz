//! User message bubbles: right-aligned fit-content surface, full Markdown
//! rendering with clickable `file://` / `@file` pills and inline embedded
//! attachments (`![name][img-1]`, `[name][file-1]`), corner grouping for
//! stacked prompts, steer header, auto-collapse with gradient fade, and hover
//! action strip (Copy, Restore hook).

use std::{collections::HashMap, fmt::Write as _, path::Path};

use rune::{El, Image, TextStyle, Transition, Tx, col, icon, row, text};
use rune_kit::{Markdown, MarkdownStyle};
use viz_client::protocol::{Prompt, PromptCause, PromptRef, ThreadId, VizUri};
use viz_transcript::EntryProvenance;

use super::{file_preview, markdown as timeline_md};
use crate::{
    app::Desktop,
    motion,
    state::User,
    theme::{
        CARD_INSET, HAIRLINE, ICON_SMALL, RADIUS_CONTROL, RADIUS_SM, RADIUS_SURFACE, READING_WIDTH,
        S2, S4, S8, S12, Size, Theme,
    },
    ui,
};

/// Maximum bubble width as a fraction of the reading lane (`~588pt`).
const BUBBLE_FRAC: f32 = 0.80;
/// Maximum user bubble width in points.
const BUBBLE_MAX_W: f32 = READING_WIDTH * BUBBLE_FRAC;
/// Height cap for auto-collapsed long user messages (`max-h-44` = `176pt`).
const COLLAPSE_HEIGHT: f32 = 176.0;
/// Bottom linear gradient fade height over clipped long messages (`28pt`).
const FADE_HEIGHT: f32 = 28.0;
/// Approximate line threshold before a user message offers auto-collapse.
const COLLAPSE_LINE_LIMIT: usize = 8;
/// Approximate wrapped characters per bubble line for collapse estimation.
const APPROX_LINE_CHARS: usize = 68;
/// Maximum display height of an inline embedded attachment image in a bubble.
const INLINE_IMAGE_MAX_H: f32 = 220.0;
/// Maximum display width of an inline embedded attachment image in a bubble.
const INLINE_IMAGE_MAX_W: f32 = 420.0;

/// Position of a user bubble within a stacked group of consecutive user
/// prompts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StackPos {
    /// Standalone user prompt.
    Single,
    /// First prompt of a stacked group (tight bottom-right corner).
    First,
    /// Middle prompt of a stacked group (tight top-right & bottom-right
    /// corners).
    Middle,
    /// Last prompt of a stacked group (tight top-right corner).
    Last,
}

impl StackPos {
    /// The position of the `nth` (1-based) of `count` consecutive prompts.
    pub const fn of(nth: usize, count: usize) -> Self {
        if count <= 1 {
            Self::Single
        } else if nth == 1 {
            Self::First
        } else if nth == count {
            Self::Last
        } else {
            Self::Middle
        }
    }

    const fn corners(self) -> [f32; 4] {
        match self {
            Self::Single => [RADIUS_SURFACE; 4],
            Self::First => [RADIUS_SURFACE, RADIUS_SURFACE, RADIUS_SM, RADIUS_SURFACE],
            Self::Middle => [RADIUS_SURFACE, RADIUS_SM, RADIUS_SM, RADIUS_SURFACE],
            Self::Last => [RADIUS_SURFACE, RADIUS_SM, RADIUS_SURFACE, RADIUS_SURFACE],
        }
    }
}

pub(super) fn continue_prompt(desktop: &Desktop, boundary: &str, theme: &Theme) -> El {
    let user = User {
        key: format!("{boundary}-continue"),
        provenance: EntryProvenance::Live,
        prompt: Prompt::new("Continue"),
        cause: PromptCause::User,
        steered: false,
    };
    user_row(desktop, &user, StackPos::Single, theme)
}

/// What sent the prompt, above it, when someone other than the user did or
/// it steered a running turn.
fn cause_header(user: &User, theme: &Theme) -> Option<El> {
    Some(match &user.cause {
        PromptCause::Reminder { .. } => {
            header("reminder-header", &ui::TIMER, "Reminder".into(), theme)
        }
        PromptCause::Schedule { name, .. } => header(
            "schedule-header",
            &ui::TIMER,
            format!("Schedule · {name}"),
            theme,
        ),
        PromptCause::Discord { .. } => header(
            "discord-header",
            &ui::DIRECT_MESSAGE,
            "Discord".into(),
            theme,
        ),
        PromptCause::User if user.steered => {
            header("steer-header", &ui::REDO2, "Steer".into(), theme)
        }
        PromptCause::User => return None,
    })
}

/// Renders one right-aligned fit-content user prompt bubble with full Markdown,
/// inline `@file` and attachment rendering, long-message collapse, and hover
/// actions.
pub fn user_row(desktop: &Desktop, user: &User, pos: StackPos, theme: &Theme) -> El {
    let model = &desktop.model;
    let fold_key = format!("{}-full", user.key);
    let collapsible =
        should_collapse(&user.prompt.text) || user.provenance.partial_entry().is_some();
    let expanded = !collapsible || model.is_fold_open(&fold_key, false);

    let side_actions = matches!(pos, StackPos::First | StackPos::Middle);
    let actions = hover_actions(desktop, user, theme);

    let mut column = col().w_full().min_w(0.0).items_end().gap(S4);

    column = column.children(cause_header(user, theme));

    if !user.prompt.text.is_empty() {
        let card = bubble(desktop, user, pos, collapsible, expanded, &fold_key, theme);
        // The bubble always sits under the same keyed parent so its identity
        // holds when a prompt sent after it moves the actions beside it (`pos`
        // turning `Single` into `First`); re-parenting would fade it out and
        // in. Only the key carries identity, so the parent may switch between
        // a row and a column (which sizes the bubble to its wrapped lines).
        let (beside, below) = if side_actions {
            (actions, None)
        } else {
            (None, actions)
        };
        let line = match beside {
            Some(strip) => row()
                .w_full()
                .justify_end()
                .min_w(0.0)
                .gap(S4)
                .center_y()
                .child(strip)
                .child(card),
            None => col().w_full().min_w(0.0).items_end().child(card),
        };
        column = column.child(line.key("bubble-line")).children(below);
    } else if let Some(strip) = actions {
        column = column.child(strip);
    }

    let row_el = row()
        .key(format!("{}-row", user.key))
        .w_full()
        .justify_end()
        .hover_group()
        .child(column);
    if collapsible {
        motion::fold_row(row_el)
    } else {
        row_el.arrives_whole()
    }
}

/// The line above a prompt that says what sent it, when not plainly the
/// user.
fn header(key: &'static str, glyph: &'static rune::Icon, label: String, theme: &Theme) -> El {
    row()
        .key(key)
        .gap(S4)
        .px(S4)
        .center_y()
        .child(icon(glyph, ICON_SMALL).color(theme.steer).a11y_hidden())
        .child(text(label).font(theme.micro_medium).color(theme.muted))
}

#[expect(
    clippy::fn_params_excessive_bools,
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "one user bubble composes its header, body, and attachment strip"
)]
fn bubble(
    desktop: &Desktop,
    user: &User,
    pos: StackPos,
    collapsible: bool,
    expanded: bool,
    fold_key: &str,
    theme: &Theme,
) -> El {
    let thread = desktop
        .model
        .selection
        .selected()
        .unwrap_or(ThreadId::from_u128(0));
    let cwd = desktop.model.thread_state().map(|st| st.cwd.as_str());
    let prepared_md = prepare_user_markdown(desktop, user, thread, cwd);
    let corners = pos.corners();
    let mut card = col()
        .key(&user.key)
        .role("article")
        .label("You")
        .max_w(BUBBLE_MAX_W)
        .min_w(0.0)
        .padding(CARD_INSET)
        .gap(S8)
        .corners(corners)
        .fill(theme.mine);
    if !theme.kit.dark {
        card = card.border(HAIRLINE, theme.hairline);
    }

    if !prepared_md.is_empty() {
        let body = user_markdown_body(desktop, user, thread, cwd, &prepared_md, theme);

        if collapsible && !expanded {
            let clipped = col()
                .key("clipped")
                .min_w(0.0)
                .max_h(COLLAPSE_HEIGHT)
                .clip_fade_linear(0.0, 0.0, 0.0, FADE_HEIGHT)
                .child(body);
            card = card.child(clipped);
        } else {
            card = card.child(body);
        }
    }

    if collapsible {
        let toggle_key = fold_key.to_owned();
        let anchor_key = user.key.clone();
        let preview_entry = user
            .provenance
            .partial_entry()
            .filter(|&(_, size)| size > viz_client::protocol::limits::AUTO_HYDRATE_ENTRY_BYTES)
            .map(|(entry, _)| entry);
        let label = if expanded {
            "Show less"
        } else {
            "Show full message"
        };
        card = card.child(
            row().justify_start().child(
                rune_kit::Button::new(label)
                    .variant(rune_kit::ButtonVariant::GhostMuted)
                    .control_size(Size::Micro.kit())
                    .on_press_tx(move |desktop: &mut Desktop, tx: &mut Tx| {
                        if let Some(entry) = preview_entry {
                            desktop.timeline_open_entry_preview(
                                anchor_key.clone(),
                                entry,
                                "Prompt".into(),
                                tx,
                            );
                        } else {
                            desktop.timeline_toggle_fold(
                                &toggle_key,
                                false,
                                Some(anchor_key.clone()),
                                Some(tx),
                            );
                        }
                    })
                    .build(&theme.kit)
                    .key("toggle-full"),
            ),
        );
    }

    card
}

#[expect(
    clippy::too_many_arguments,
    reason = "the user Markdown body threads its source, palette, and measurement through one builder"
)]
fn user_markdown_body(
    desktop: &Desktop,
    user: &User,
    thread: ThreadId,
    cwd: Option<&str>,
    source: &str,
    theme: &Theme,
) -> El {
    let mut image_map: HashMap<String, Image> = HashMap::new();
    for att in user.prompt.attachments() {
        if att.mime.starts_with("image/")
            && let Some(img) = desktop.thread_attachment_image(thread, &att.id)
            && img.is_ready()
            && img.error().is_none()
        {
            image_map.insert(
                VizUri::Attachment {
                    thread,
                    id: att.id.clone(),
                }
                .to_string(),
                img.clone(),
            );
        }
    }

    let border = theme.hairline;
    let prepared = timeline_md::prepare_entity_markdown(source, &desktop.model);
    let mut md = timeline_md::with_entity_pills(
        Markdown::new(prepared.text.into_owned())
            .style(user_markdown_style(theme))
            .selectable(true)
            .copy_source(true)
            .scroll_wide(true),
        prepared.tooltips,
        cwd,
        theme,
    );

    if !image_map.is_empty() {
        md = md
            .images(move |src| image_map.get(src).cloned())
            .image_frame(move |el, frame| {
                let cap_w = frame
                    .image
                    .size()
                    .map_or(INLINE_IMAGE_MAX_W, |[width, height]| {
                        #[expect(
                            clippy::cast_precision_loss,
                            reason = "image dimensions fit comfortably in f32 layout bounds"
                        )]
                        let (wf, hf) = (width as f32, (height.max(1)) as f32);
                        let aspect = wf / hf;
                        wf.min(INLINE_IMAGE_MAX_W).min(INLINE_IMAGE_MAX_H * aspect)
                    });
                let open_src = frame.src.to_owned();
                el.max_w(cap_w)
                    .radius(RADIUS_CONTROL)
                    .clip_rounded(RADIUS_CONTROL)
                    .border(HAIRLINE, border)
                    .on_press_tx(move |desktop: &mut Desktop, tx: &mut Tx| {
                        desktop.timeline_open_url(&open_src, tx);
                    })
            });
    }

    md.build(&theme.kit).key("text").min_w(0.0)
}

fn user_markdown_style(theme: &Theme) -> MarkdownStyle {
    let table_font = TextStyle {
        size: 13.0,
        line_height: 20.0,
        ..theme.body
    };
    let code_bg = if theme.kit.dark {
        theme.canvas.alpha(0.55)
    } else {
        theme.text.alpha(0.06)
    };
    let code_border = if theme.kit.dark {
        theme.hairline
    } else {
        theme.border_control
    };
    let style = theme
        .markdown()
        .body_font(theme.body)
        .text(theme.text)
        .inline_code_bg(code_bg)
        .inline_code_pad(4.0)
        .code_block(code_bg, code_border)
        .code_block_padding(S12, 8.0)
        .code_margin(6.0, 8.0)
        .text_width(2.0_f32.mul_add(-CARD_INSET, BUBBLE_MAX_W));
    timeline_md::with_table_style(style, table_font, (10.0, 6.0), (6.0, 8.0), false, theme)
}

/// Resolves canonical prompt anchors to timeline links and images.
fn prepare_user_markdown(
    desktop: &Desktop,
    user: &User,
    thread: ThreadId,
    cwd: Option<&str>,
) -> String {
    let mut md = String::new();
    let mut end = 0;
    for anchor in user.prompt.anchors() {
        md.push_str(&user.prompt.text[end..anchor.range.start]);
        end = anchor.range.end;
        let mut image = false;
        let target = match anchor.target {
            PromptRef::File { path, .. } => Some(context_file_url(path, cwd)),
            PromptRef::Link { uri, .. } => Some(uri.clone()),
            PromptRef::Thread { thread } => Some(
                VizUri::Thread {
                    thread: *thread,
                    entry: None,
                }
                .to_string(),
            ),
            PromptRef::Model {
                harness,
                model,
                thinking,
            } => Some(
                VizUri::Model {
                    harness: harness.clone(),
                    model: model.clone(),
                    thinking: thinking.clone(),
                }
                .to_string(),
            ),
            PromptRef::Attachment { id, mime, .. } => {
                image = mime.starts_with("image/")
                    && desktop
                        .thread_attachment_image(thread, id)
                        .is_some_and(|img| img.is_ready() && img.error().is_none());
                Some(
                    VizUri::Attachment {
                        thread,
                        id: id.clone(),
                    }
                    .to_string(),
                )
            }
            PromptRef::Environment { .. } => None,
        };
        if let Some(url) = target {
            let prefix = if image { "!" } else { "" };
            let label = timeline_md::escape_link_label(&anchor.label);
            write!(md, "{prefix}[{label}](<{url}>)").expect("writing to a String cannot fail");
        } else {
            md.push_str(&anchor.label);
        }
    }
    md.push_str(&user.prompt.text[end..]);
    md
}

fn context_file_url(path: &str, cwd: Option<&str>) -> String {
    if Path::new(path).is_absolute()
        && let Some(url) = file_preview::path_to_file_url(path)
    {
        return url;
    }
    if let Some(root) = cwd {
        let joined = Path::new(root).join(path);
        if let Some(url) = file_preview::path_to_file_url(&joined.to_string_lossy()) {
            return url;
        }
    }
    VizUri::File {
        path: path.to_owned(),
        lines: None,
    }
    .to_string()
}

fn hover_actions(desktop: &Desktop, user: &User, theme: &Theme) -> Option<El> {
    if user.prompt.text.is_empty() && user.provenance == EntryProvenance::Live {
        return None;
    }
    let copy_key = format!("copy-{}", user.key);
    let copied = desktop.model.timeline.copied_key.as_deref() == Some(copy_key.as_str());

    let actions = row()
        .key(format!("{}-actions", user.key))
        .h(Size::Small.height())
        .gap(S2)
        .px(S4)
        .center_y()
        .group_opacity(0.0, 1.0);

    Some(actions.children(copy_action(user, copied, theme)))
}

fn copy_action(user: &User, copied: bool, theme: &Theme) -> Option<El> {
    if let Some((entry, _)) = user.provenance.partial_entry() {
        let key = user.key.clone();
        return Some(copy_morph_button(
            "copy-user",
            "Copy message",
            copied,
            move |desktop: &mut Desktop, tx: &mut Tx| {
                desktop.timeline_copy_prompt(key.clone(), entry, tx);
            },
            theme,
        ));
    }
    if user.prompt.text.is_empty() {
        return None;
    }
    let text_copy = user.prompt.display_text();
    let copy_id = format!("copy-{}", user.key);
    let copy_btn = copy_morph_button(
        "copy-user",
        "Copy message",
        copied,
        move |desktop: &mut Desktop, tx: &mut Tx| {
            desktop.timeline_copy_with_feedback(copy_id.clone(), text_copy.clone(), tx);
        },
        theme,
    );
    Some(copy_btn)
}

/// Compact `24×24` Copy button with in-place `Copy <-> Check` icon morph.
pub fn copy_morph_button(
    key: &'static str,
    label: &'static str,
    copied: bool,
    on_press: impl Fn(&mut Desktop, &mut Tx) + 'static,
    theme: &Theme,
) -> El {
    let glyph = if copied { &ui::CHECK } else { &ui::COPY };
    let color = if copied { theme.success } else { theme.muted };
    let state_key = if copied { "done" } else { "copy" };
    let side = Size::Small.height();
    row()
        .key(key)
        .role("button")
        .label(label)
        .help(label)
        .size(side, side)
        .center()
        .radius(Size::Small.radius())
        .hover(theme.hover_wash)
        .press(theme.pressed_wash)
        .focusable(true)
        .focus_ring(HAIRLINE, -HAIRLINE, theme.accent)
        .press_scale(motion::PRESS_SCALE)
        .on_press_tx(on_press)
        .child({
            let glyph_size = Size::Small.icon_size();
            let morph = Transition::scale(motion::MORPH_SCALE)
                .allow_small_scale()
                .combined(Transition::opacity())
                .springs(motion::QUICK_PAIR);
            row()
                .key("morph")
                .size(glyph_size, glyph_size)
                .center()
                .dissolve()
                .child_exit(morph)
                .a11y_hidden()
                .child(
                    icon(glyph, glyph_size)
                        .key(state_key)
                        .color(color)
                        .transition(morph),
                )
        })
}

fn should_collapse(text: &str) -> bool {
    let estimated_lines: usize = text
        .lines()
        .map(|line| (line.chars().count() / APPROX_LINE_CHARS).max(1))
        .sum();
    estimated_lines > COLLAPSE_LINE_LIMIT
}
