//! Composer card surface: `TextEdit` with atomic `Mark::Pill` inline chips,
//! drag-and-drop accent frame, prompt history recall, length warning, and
//! footer controls (no voice input).

use rune::{El, Key, KeyEvent, ScrollSpec, Tx, col, row, text, text_input};

use super::{
    actions::{PillPalette, primary_actions},
    attachments, completion, markdown, toolbar,
};
use crate::{
    app::Desktop,
    attachments as attachment_io, motion,
    state::{PROMPT_CHAR_LIMIT, PROMPT_WARN_LIMIT},
    theme::{HAIRLINE, RADIUS_SURFACE, S4, S8, S14, S16, S40, S44, Theme},
};

/// Maximum visible lines before vertical scrolling inside the composer input.
const MAX_LINES: usize = 9;
/// Key of the composer's auto-growing draft scroll viewport.
const DRAFT_SCROLL_KEY: &str = "composer-draft-scroll";

/// Builds the flat composer card with inline chips, attachments strip,
/// drag-over highlight, footer controls, and circular primary CTA.
#[expect(
    clippy::too_many_lines,
    reason = "the composer editor card composes its field, hints, and footer in one tree"
)]
pub fn card(
    desktop: &Desktop,
    is_home: bool,
    window: [f32; 2],
    theme: &Theme,
    layer: &mut Vec<El>,
) -> El {
    let model = &desktop.model;
    let placeholder = if model.connected() {
        "Ask anything. @ files, ^ models, & threads, $ skills, / commands"
    } else {
        "Offline"
    };

    let field = draft_field(desktop, placeholder, theme);

    let has_attachments = !model.composer.draft.attachments.is_empty();
    let border = if model.composer.drag_over {
        theme.accent
    } else if desktop.widgets.draft.focused {
        theme.border_strong
    } else {
        theme.border_control
    };

    let attach = (model.connected()
        && (is_home || model.selection.new_thread().is_some() || model.thread_state().is_some()))
    .then(|| attachment_io::button(desktop, theme));

    let footer = row()
        .key("composer-toolbar")
        .w_full()
        .h(S40)
        .px(S8)
        .pb(S8)
        .gap(S4)
        .center_y()
        .instant_changes()
        .children(attach)
        .child(rune::spacer())
        .child(
            row()
                .key("composer-right-controls")
                .gap(S8)
                .center_y()
                .min_w(0.0)
                .shrink()
                .child(
                    toolbar::toolbar(desktop, window, theme, layer)
                        .shrink()
                        .min_w(0.0),
                )
                .child(primary_actions(desktop, theme)),
        );

    let card = col()
        .key("composer-card")
        .paint_order(30)
        .w_full()
        .radius(RADIUS_SURFACE)
        .fill(theme.surface)
        .border(HAIRLINE, border)
        .children(attachments::strip(desktop, theme))
        .child(
            col()
                .w_full()
                .px(S16)
                .pt(if has_attachments { S8 } else { S14 })
                .pb(S8)
                .min_h(S44)
                .child(draft_scroll(field, theme)),
        )
        .children(length_warning(desktop, theme))
        .child(footer);

    let card = motion::shared_surface("composer-shell", card);

    if model.can_attach_here() {
        card.on_drop_files(attachment_io::drop_files).on_drop_hover(
            |desktop: &mut Desktop, over, tx| {
                desktop.composer_set_drag_over(over, tx);
            },
        )
    } else {
        card
    }
}

fn draft_scroll(field: El, theme: &Theme) -> El {
    let line = theme.body.line_px();
    #[expect(
        clippy::cast_precision_loss,
        reason = "MAX_LINES is a small single-digit constant"
    )]
    let max_h = MAX_LINES as f32 * line;
    col()
        .key(DRAFT_SCROLL_KEY)
        .w_full()
        .shrink()
        .min_h(line)
        .max_h(max_h)
        .scroll(ScrollSpec::default())
        .child(field.animate_edit_layout())
}

fn draft_changed(desktop: &mut Desktop, tx: &mut Tx) {
    desktop.update_draft_outline();
    desktop.composer_draft_changed(Some(tx));
    let cursor = desktop.draft_cursor();
    desktop.composer_poll_completion(tx.clock(), &cursor, tx);
}

fn draft_field(desktop: &Desktop, placeholder: &'static str, theme: &Theme) -> El {
    let pill_theme = PillPalette::from_theme(theme);
    let md = desktop.widgets.draft_outline.decorations();
    let mut input = text_input(&desktop.widgets.draft, theme.body)
        .key("draft")
        .label("Message")
        .w_full()
        .color(theme.text)
        .caret(theme.accent, theme.kit.selection())
        .placeholder(placeholder, theme.faint);
    if !md.spans.is_empty() {
        input = input.decorations(md.spans.as_slice());
    }
    if !md.strikes.is_empty() {
        input = input.strikes(
            md.strikes
                .iter()
                .map(|strike| (strike.start, strike.end, strike.color)),
        );
    }
    input
        .pill_style(move |id| pill_theme.style(id))
        .spellcheck(true)
        .on_edit(|desktop: &mut Desktop| &mut desktop.widgets.draft)
        .on_input_change(draft_changed)
        .on_input_paste(attachment_io::paste)
        .on_input_key(on_draft_key)
        .on_focus_change(draft_focus_changed)
        .on_submit(|desktop: &mut Desktop, tx| {
            desktop.composer_send_input(tx);
        })
}

/// Reports a draft focus change immediately so completion opens or closes with
/// focus without the frame poll comparing focus state.
fn draft_focus_changed(desktop: &mut Desktop, focused: bool, tx: &mut Tx) {
    let cursor = crate::state::DraftCursor {
        focused,
        ..desktop.draft_cursor()
    };
    desktop.composer_poll_completion(tx.clock(), &cursor, tx);
}

fn length_warning(desktop: &Desktop, theme: &Theme) -> Option<El> {
    let char_count = desktop.widgets.draft_outline.char_count;
    (char_count > PROMPT_WARN_LIMIT).then(|| {
        let over = char_count > PROMPT_CHAR_LIMIT;
        let color = if over { theme.danger } else { theme.warning };
        let label = if over {
            format!("Prompt exceeds limit ({char_count} / {PROMPT_CHAR_LIMIT} chars)")
        } else {
            format!("Long prompt ({char_count} / {PROMPT_CHAR_LIMIT} chars)")
        };
        row()
            .key("length-warning")
            .w_full()
            .px(S16)
            .pb(S4)
            .child(text(label).font(theme.small).color(color).role("status"))
    })
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "rune::Key covers the whole keyboard; this handler intercepts only history keys"
)]
fn on_draft_key(desktop: &mut Desktop, ev: &KeyEvent, tx: &mut Tx) -> bool {
    desktop.refresh_draft_marks();
    if crate::requests::on_draft_key(desktop, ev, tx) || completion::on_key(desktop, ev, tx) {
        return true;
    }
    let edit = &mut desktop.widgets.draft;
    let before = (edit.text.len(), edit.anchor, edit.focus);
    if markdown::handle_key(edit, &desktop.widgets.draft_outline, ev) {
        if before != (edit.text.len(), edit.anchor, edit.focus) {
            draft_changed(desktop, tx);
        }
        return true;
    }
    if ev.key == Key::Escape
        && desktop.model.busy()
        && desktop.widgets.draft.text.is_empty()
        && desktop.model.composer.open_picker.is_none()
    {
        desktop.composer_abort(tx);
        return true;
    }
    if !ev.mods.ctrl
        && !ev.mods.cmd
        && !ev.mods.alt
        && !ev.mods.shift
        && desktop.widgets.draft.preedit().is_none()
    {
        let empty = desktop.widgets.draft.text.is_empty();
        let browsing_single_line = desktop.model.composer.history_cursor.is_some()
            && !desktop.widgets.draft.text.contains('\n')
            && desktop.widgets.draft.anchor == desktop.widgets.draft.focus
            && (desktop.widgets.draft.focus == 0
                || desktop.widgets.draft.focus == desktop.widgets.draft.text.len());
        match ev.key {
            Key::Up if empty || browsing_single_line => {
                desktop.composer_history_step(true, tx);
                return true;
            }
            Key::Down if browsing_single_line => {
                desktop.composer_history_step(false, tx);
                return true;
            }
            _ => {}
        }
    }
    false
}
