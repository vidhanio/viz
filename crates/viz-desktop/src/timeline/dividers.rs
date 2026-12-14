//! System dividers (compaction, continuation, turn stop status,
//! omitted entry chunk loader), non-text media cards, and inline turn error
//! banners.

use rune::{El, Tx, col, icon, row, text};
use rune_kit_core::ButtonVariant;
use viz_client::protocol::{CompactionStatus, ContentKind};

use crate::{
    app::Desktop,
    motion,
    state::{CompactionRow, FailureReason, MediaRow, SessionMessageRow},
    theme::{
        CARD_INSET, HAIRLINE, ICON_MD, ICON_SMALL, RADIUS_CARD, RADIUS_SM, S2, S4, S6, S8, S12,
        Size, Theme,
    },
    ui::{self, Tone},
};

/// Horizontal-rule centered divider for a context compaction event (`before →
/// after tokens` when known, destructive-tinted rules and inline error on
/// failure) plus an expandable summary panel when the harness supplies one.
pub fn compaction_divider(desktop: &Desktop, notice: &CompactionRow, theme: &Theme) -> El {
    let fold = (!notice.summary.trim().is_empty()).then(|| {
        let key = format!("{}-summary", notice.key);
        let open = desktop.model.is_fold_open(&key, false);
        SummaryFold { key, open }
    });
    let has_summary = fold.is_some();
    let open = fold.as_ref().is_some_and(|fold| fold.open);
    let failed = notice.status == CompactionStatus::Failed;
    let rule_color = if failed {
        theme.danger.alpha(0.30)
    } else {
        theme.hairline
    };
    let pill = compaction_pill(notice, fold, theme);
    let line = row()
        .key(format!("{}-line", notice.key))
        .role("separator")
        .w_full()
        .py(S6)
        .gap(S12)
        .center_y()
        .child(
            rune::el()
                .h(HAIRLINE)
                .grow(1.0)
                .w(0.0)
                .fill(rule_color)
                .a11y_hidden(),
        )
        .child(pill)
        .child(
            rune::el()
                .h(HAIRLINE)
                .grow(1.0)
                .w(0.0)
                .fill(rule_color)
                .a11y_hidden(),
        );

    let mut block = col().key(notice.key.clone()).w_full().child(line);
    if open {
        block = block.child(compaction_summary_panel(&notice.summary, theme));
    }
    if has_summary {
        motion::fold_row(block)
    } else {
        block
    }
}

fn compaction_summary_panel(summary: &str, theme: &Theme) -> El {
    col().key("summary").w_full().pb(S6).child(
        col()
            .w_full()
            .padding(CARD_INSET)
            .radius(RADIUS_CARD)
            .fill(theme.surface_recessed)
            .border(HAIRLINE, theme.hairline)
            .child(
                text(summary.trim())
                    .font(theme.small)
                    .color(theme.muted)
                    .wrap()
                    .selectable(true)
                    .selection_color(theme.kit.selection()),
            ),
    )
}

fn compaction_content(notice: &CompactionRow, theme: &Theme) -> (El, &'static str) {
    let failed = notice.status == CompactionStatus::Failed;
    let label = viz_transcript::present::compaction_heading(notice.status);
    let (glyph, color) = match notice.status {
        CompactionStatus::InProgress | CompactionStatus::Completed => (&ui::MINIMIZE2, theme.muted),
        CompactionStatus::Failed => (&ui::CIRCLE_ALERT, theme.danger),
        CompactionStatus::Cancelled => (&ui::CIRCLE_STOP, theme.muted),
    };
    let mut inner = row()
        .gap(S6)
        .center_y()
        .shrink()
        .min_w(0.0)
        .child(icon(glyph, ICON_SMALL).color(color).a11y_hidden())
        .child(text(label).font(theme.small).color(color));
    if notice.status == CompactionStatus::Completed
        && let (Some(before), Some(after)) = (notice.tokens_before, notice.tokens_after)
    {
        inner = inner
            .child(
                text(viz_transcript::present::format_tokens(before))
                    .font(theme.small)
                    .color(theme.muted),
            )
            .child(
                icon(&ui::ARROW_RIGHT, ICON_SMALL)
                    .color(theme.faint)
                    .a11y_hidden(),
            )
            .child(
                text(format!(
                    "{} tokens",
                    viz_transcript::present::format_tokens(after)
                ))
                .font(theme.small)
                .color(theme.muted),
            );
    }
    if failed
        && let Some(err) = notice
            .error
            .as_deref()
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
    {
        inner = inner.child(
            text(format!("· {err}"))
                .font(theme.small)
                .color(theme.danger.alpha(0.82))
                .truncate()
                .shrink()
                .min_w(0.0),
        );
    }
    (inner, label)
}

struct SummaryFold {
    key: String,
    open: bool,
}

fn compaction_pill(notice: &CompactionRow, fold: Option<SummaryFold>, theme: &Theme) -> El {
    let (content, label) = compaction_content(notice, theme);
    let mut pill = row()
        .key(format!("{}-pill", notice.key))
        .px(S8)
        .py(S4)
        .gap(S6)
        .center_y()
        .shrink()
        .min_w(0.0)
        .radius(RADIUS_SM)
        .child(content);
    if notice.status == CompactionStatus::Failed
        && let Some(err) = notice
            .error
            .as_deref()
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
    {
        pill = pill.help(err.to_owned());
    }
    if let Some(SummaryFold { key, open }) = fold {
        pill = ui::disclosure(pill, open, theme)
            .label(label)
            .on_press(super::toggle_fold(key, false, None))
            .child(ui::disclosure_chevron(open, ICON_SMALL, theme));
    }
    pill
}

/// Hairline-flanked divider for a non-default ACP stop reason (`max_tokens`,
/// `refusal`, etc.).
pub fn status_divider(
    key: &str,
    stop_reason: &viz_client::protocol::StopReason,
    words: &str,
    theme: &Theme,
) -> El {
    let glyph = if *stop_reason == viz_client::protocol::StopReason::Cancelled {
        &ui::CIRCLE_STOP
    } else {
        &ui::INFO
    };
    hairline_divider(key, glyph, words, theme.muted, theme).role("status")
}

/// Compact surface card for non-text ACP media blocks (`Image`, `Audio`,
/// `ResourceLink`, `Resource`).
#[expect(
    clippy::too_many_lines,
    reason = "one media card composes its preview, caption, and lightbox trigger"
)]
pub fn media_card(desktop: &Desktop, media: &MediaRow, theme: &Theme) -> El {
    let (label, glyph) = match media.block.kind {
        ContentKind::Image => ("Image", &ui::FILE),
        ContentKind::Audio => ("Audio", &ui::FILE),
        ContentKind::ResourceLink => ("Resource link", &ui::LINK),
        ContentKind::Resource => ("Resource", &ui::PAPERCLIP),
        ContentKind::Text | ContentKind::Other => ("Attachment", &ui::PAPERCLIP),
    };
    let name = media
        .block
        .payload
        .get("name")
        .or_else(|| media.block.payload.get("title"))
        .or_else(|| media.block.payload.get("uri"))
        .or_else(|| media.block.payload.get("mimeType"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or(label);
    let uri = media
        .block
        .payload
        .get("uri")
        .and_then(serde_json::Value::as_str)
        .filter(|url| url.starts_with("http://") || url.starts_with("https://"))
        .map(str::to_owned);

    let mut card = row()
        .key("card")
        .w_full()
        .px(CARD_INSET)
        .py(S8)
        .gap(S8)
        .center_y()
        .radius(RADIUS_CARD)
        .fill(theme.surface)
        .border(HAIRLINE, theme.hairline)
        .child(icon(glyph, ICON_MD).color(theme.muted).a11y_hidden())
        .child(
            rune_kit_core::Badge::new(label)
                .build(&theme.kit)
                .key("kind"),
        )
        .child(
            text(name)
                .font(theme.small)
                .color(theme.text)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .truncate(),
        );

    if let (Some(_), Some(blob)) = (desktop.model.selection.selected(), &media.blob) {
        let id = blob.id.clone();
        let preview_name = name.to_owned();
        card = card.child(
            rune_kit_core::Button::new("Preview")
                .variant(ButtonVariant::GhostMuted)
                .control_size(Size::Micro.kit())
                .icon(&ui::EYE)
                .on_press(move |desktop: &mut Desktop, tx: &mut Tx| {
                    desktop.timeline_open_attachment_preview(id.clone(), preview_name.clone(), tx);
                })
                .build(&theme.kit)
                .key("preview"),
        );
    }

    if let Some(url) = uri {
        card = card.child(
            rune_kit_core::Button::new("Open")
                .variant(ButtonVariant::GhostMuted)
                .control_size(Size::Micro.kit())
                .icon(&ui::EXTERNAL_LINK)
                .on_press(move |desktop: &mut Desktop, tx: &mut Tx| {
                    desktop.timeline_open_url(&url, tx);
                })
                .build(&theme.kit)
                .key("open"),
        );
    }

    col().key(media.key.clone()).w_full().py(S4).child(card)
}

/// Compact surface card for an inter-session message (`SessionMessageRow`).
pub fn session_message_card(desktop: &Desktop, message: &SessionMessageRow, theme: &Theme) -> El {
    let subagents = desktop
        .model
        .thread_state()
        .map_or(&[][..], |state| state.subagents.as_slice());
    let heading = viz_transcript::present::format_session_message_heading(message, subagents);
    let mut card = col()
        .key("card")
        .w_full()
        .px(CARD_INSET)
        .py(S8)
        .gap(S6)
        .radius(RADIUS_CARD)
        .fill(theme.surface)
        .border(HAIRLINE, theme.hairline)
        .child(
            row()
                .w_full()
                .gap(S6)
                .center_y()
                .child(icon(&ui::BOT, ICON_MD).color(theme.delegated).a11y_hidden())
                .child(
                    text(heading)
                        .font(theme.small_medium)
                        .color(theme.text)
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0)
                        .truncate(),
                ),
        );
    let body = message.text.trim();
    if !body.is_empty() {
        card = card.child(
            text(body)
                .font(theme.small)
                .color(theme.muted)
                .wrap()
                .selectable(true)
                .selection_color(theme.kit.selection()),
        );
    }
    col().key(message.key.clone()).w_full().py(S4).child(card)
}

/// Inline turn error row: the failure's kind and message, a dismiss, and on
/// the latest turn a quiet `Continue` that asks the agent to pick up where it
/// stopped.
#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "the error banner composes its classification, copy, and retry action"
)]
pub fn error_banner(
    desktop: &Desktop,
    key: &str,
    failure: Option<&viz_client::protocol::RunFailure>,
    message: &str,
    latest: bool,
    theme: &Theme,
) -> Option<El> {
    if desktop.model.timeline.dismissed_errors.contains(key) {
        return None;
    }
    let tone = match failure.map(|failure| failure.reason) {
        Some(
            FailureReason::Transient
            | FailureReason::RateLimited
            | FailureReason::QuotaExhausted
            | FailureReason::ContextExhausted,
        ) => Tone::Warning,
        Some(
            FailureReason::Auth
            | FailureReason::Policy
            | FailureReason::Refused
            | FailureReason::Invalid
            | FailureReason::HarnessLost,
        )
        | None => Tone::Danger,
    };
    let ink = tone.color(theme);
    let dismiss_key = key.to_owned();
    let mut actions = row().gap(S2).center_y();
    if latest
        && desktop.model.connected()
        && !desktop.model.busy()
        && failure.map(|failure| failure.reason) != Some(FailureReason::Auth)
    {
        actions = actions.child(
            rune_kit_core::Button::new("Continue")
                .variant(ButtonVariant::GhostMuted)
                .control_size(Size::Micro.kit())
                .icon(&ui::ROTATE_CCW)
                .on_press(|desktop: &mut Desktop, tx: &mut Tx| {
                    desktop.timeline_resume(tx);
                })
                .build(&theme.kit)
                .key("continue"),
        );
    }
    actions = actions.child(
        rune_kit_core::IconButton::new(&ui::CLOSE)
            .help("Dismiss")
            .variant(rune_kit_core::IconButtonVariant::GhostMuted)
            .control_size(Size::Micro.kit())
            .on_press(move |desktop: &mut Desktop, tx: &mut Tx| {
                desktop.timeline_dismiss_error(dismiss_key.clone(), tx);
            })
            .build(&theme.kit)
            .key("dismiss"),
    );
    let body = col()
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .gap(S2)
        .child(
            text(viz_transcript::present::run_error_heading(failure))
                .font(theme.small_medium)
                .color(theme.text),
        )
        .children((!message.trim().is_empty()).then(|| {
            text(message.trim())
                .font(theme.small)
                .color(theme.muted)
                .wrap_anywhere()
        }))
        .children(
            failure
                .and_then(|failure| {
                    viz_transcript::present::run_failure_certainty_note(failure.certainty)
                })
                .map(|note| {
                    text(note)
                        .font(theme.small)
                        .color(theme.muted)
                        .wrap_anywhere()
                }),
        );
    Some(
        col().key(key.to_owned()).w_full().py(S6).child(
            row()
                .key("error")
                .role("alert")
                .w_full()
                .pl(S12)
                .pr(S6)
                .py(S8)
                .gap(S8)
                .radius(RADIUS_CARD)
                .fill(ink.alpha(0.06))
                .border(HAIRLINE, ink.alpha(0.22))
                .child(
                    icon(tone.glyph(), ICON_SMALL)
                        .color(ink)
                        .mt(3.0)
                        .a11y_hidden(),
                )
                .child(body)
                .child(actions),
        ),
    )
}

fn hairline_divider(
    key: &str,
    glyph: &'static rune::Icon,
    label: &str,
    color: rune::Color,
    theme: &Theme,
) -> El {
    row()
        .key(key.to_owned())
        .w_full()
        .py(S6)
        .gap(S8)
        .center_y()
        .child(ui::rule(theme).grow(1.0).w(0.0))
        .child(
            row()
                .gap(S6)
                .center_y()
                .child(icon(glyph, ICON_SMALL).color(theme.faint).a11y_hidden())
                .child(text(label).font(theme.micro).color(color)),
        )
        .child(ui::rule(theme).grow(1.0).w(0.0))
}
