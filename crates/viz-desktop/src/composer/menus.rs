//! Flat base16 completion surface anchored above the composer card for `@`
//! files, `^` models & thinking levels, `&` threads, `/` commands,
//! and `$` skills.

use rune::{Color, El, col, icon, row, spacer, text};
use rune_kit::{Badge, BadgeVariant, Placement, PopupItem, PopupList};
use viz_client::{
    protocol::{FileSearchKind, FileSearchMatch, RunStatus, ThreadStatus},
    triage::{Attention, Shelf},
};

use super::COMPLETION_LIST;
use crate::{
    app::Desktop,
    state::{
        CompletionKind, ModelEntry, SkillEntry, SlashEntry, ThreadMentionEntry, ThreadMentionKind,
        matching_commands, matching_files, matching_models_counted, matching_skills,
        matching_threads,
    },
    theme::{ICON_MD, ICON_SMALL, RADIUS_XS, S2, S4, S6, S8, S10, S24, S32, Theme},
    ui,
};

/// The dot, icon, subtitle, and badge that distinguish one mention row.
struct MentionVisual {
    dot_color: Color,
    lead_glyph: &'static rune::Icon,
    subtitle: Option<String>,
    badge: Option<El>,
}

/// Element key of the composer card the completion panel anchors to.
const ANCHOR: &str = "composer-card";
/// Nominal width of the completion panel in points.
const WIDTH: f32 = 468.0;
/// Maximum height of the scrollable result list in points.
const MAX_LIST_HEIGHT: f32 = 316.0;
/// Fixed height of the pinned `^` thinking-level bar in points.
const THINKING_BAR_HEIGHT: f32 = 34.0;

/// Mounts the completion surface into `layer` while the draft field holds an
/// active `@`, `^`, `&`, `/`, or `$` token.
#[expect(
    clippy::too_many_lines,
    reason = "single exhaustive dispatcher across all six completion trigger kinds"
)]
pub(super) fn popup(desktop: &Desktop, window_width: f32, theme: &Theme, layer: &mut Vec<El>) {
    let model = &desktop.model;
    let completion = &model.composer.completion;
    let Some(token) = completion
        .token
        .as_ref()
        .filter(|_| !completion.dismissed && desktop.widgets.draft.focused)
    else {
        return;
    };

    let mut thinking_hint = false;
    let mut thinking_strip: Option<El> = None;
    let mut total_matches: Option<usize> = None;
    let mut loading = false;
    let active;
    let (sigil, sigil_color, title, rows, empty): (&str, Color, &str, Vec<PopupItem>, &str) =
        match token.kind {
            CompletionKind::File => {
                let files = matching_files(model, &token.query);
                active = completion.highlighted.min(files.len().saturating_sub(1));
                let empty = match &completion.files {
                    None if model.selection.selected().is_some()
                        || model.project_path().is_some() =>
                    {
                        loading = true;
                        "Searching workspace files…"
                    }
                    Some(Err(_)) => "File search failed.",
                    _ => "No matching files or folders.",
                };
                let rows = files
                    .iter()
                    .enumerate()
                    .map(|(idx, file)| file_row(idx, file, idx == active, theme))
                    .collect();
                ("@", theme.info, "Files", rows, empty)
            }
            CompletionKind::Model => {
                let (models, total) = matching_models_counted(model, &token.query);
                total_matches = Some(total);
                active = completion.highlighted.min(models.len().saturating_sub(1));
                let any_thinking = models.iter().any(|entry| !entry.thinking_levels.is_empty());
                if let Some(active_entry) = models.get(active) {
                    thinking_hint = !active_entry.thinking_levels.is_empty();
                    if any_thinking {
                        let selected = active_entry.effective_thinking(completion.thinking_index);
                        thinking_strip = Some(thinking_bar(active, active_entry, selected, theme));
                    }
                }
                let rows = models
                    .iter()
                    .enumerate()
                    .map(|(idx, entry)| {
                        let is_active = idx == active;
                        let selected_thinking = if is_active {
                            entry.effective_thinking(completion.thinking_index)
                        } else {
                            entry.matched_thinking
                        };
                        model_row(idx, entry, is_active, selected_thinking, theme)
                    })
                    .collect();
                (
                    "^",
                    theme.delegated,
                    "Models & thinking",
                    rows,
                    "No matching models across configured harnesses.",
                )
            }
            CompletionKind::Thread => {
                let items = matching_threads(model, &token.query);
                active = completion.highlighted.min(items.len().saturating_sub(1));
                let now = model.disclosure.tool_clock;
                let rows = items
                    .iter()
                    .enumerate()
                    .map(|(idx, entry)| {
                        thread_mention_row(model, idx, entry, idx == active, now, theme)
                    })
                    .collect();
                (
                    "&",
                    theme.accent_text,
                    "Threads",
                    rows,
                    "No matching threads.",
                )
            }
            CompletionKind::Slash => {
                let commands = matching_commands(model, &token.query, token.range.start == 0);
                active = completion.highlighted.min(commands.len().saturating_sub(1));
                let rows = commands
                    .iter()
                    .enumerate()
                    .map(|(idx, entry)| slash_row(idx, entry, idx == active, theme))
                    .collect();
                (
                    "/",
                    theme.text_secondary,
                    "Commands",
                    rows,
                    "No matching commands.",
                )
            }
            CompletionKind::Skill => {
                let skills = matching_skills(model, &token.query);
                active = completion.highlighted.min(skills.len().saturating_sub(1));
                let rows = skills
                    .iter()
                    .enumerate()
                    .map(|(idx, entry)| skill_row(idx, entry, theme))
                    .collect();
                (
                    "$",
                    theme.steer,
                    "Skills",
                    rows,
                    "No skills found. Try / to browse commands.",
                )
            }
        };

    let width = WIDTH.min((window_width - S24).max(280.0));
    let count = rows.len();
    let total = total_matches.unwrap_or(count);

    let header = header_bar(sigil, sigil_color, title, count, total, loading, theme);
    let footer = footer_hints(token.kind, thinking_hint, theme);
    let mut shell = ui::combobox_shell(COMPLETION_LIST)
        .width(width)
        .header(header)
        .footer_full_bleed(footer);
    shell = if rows.is_empty() {
        shell.empty(ui::list_status(empty, loading, theme))
    } else {
        shell.list(list(token.kind, title, rows, active, theme))
    };
    if let Some(strip) = thinking_strip {
        shell = shell.strip(strip);
    }

    let frame = shell.build(theme).preserve_focus_on_press(true);
    layer.push(rune_kit::popover::anchored(
        &theme.overlay,
        frame,
        ANCHOR,
        Placement::TopStart,
        S6,
    ));
}

#[expect(
    clippy::too_many_arguments,
    reason = "the completion header composes its sigil, count, and loading state"
)]
fn header_bar(
    sigil: &str,
    sigil_color: Color,
    title: &str,
    count: usize,
    total: usize,
    loading: bool,
    theme: &Theme,
) -> El {
    let badge_bg = sigil_color.alpha(if theme.kit.dark { 0.16 } else { 0.12 });
    let mut bar = row()
        .key("completion-header")
        .w_full()
        .h(S32)
        .px(S10)
        .gap(S8)
        .center_y()
        .fill(theme.surface_recessed)
        .child(
            row()
                .min_w(18.0)
                .h(18.0)
                .px(S4)
                .center()
                .radius(RADIUS_XS)
                .fill(badge_bg)
                .child(text(sigil).font(theme.mono_micro).color(sigil_color))
                .a11y_hidden(),
        )
        .child(
            text(title)
                .font(theme.small_medium)
                .color(theme.text_strong),
        )
        .child(spacer());

    if loading {
        bar = bar.child(ui::radar(ICON_SMALL, theme.muted, theme));
    } else if count > 0 {
        let summary = if total > count {
            format!("{count} of {total}")
        } else if count == 1 {
            "1 match".to_owned()
        } else {
            format!("{count} matches")
        };
        bar = bar.child(text(summary).font(theme.micro).color(theme.faint));
    }
    bar
}

fn footer_hints(kind: CompletionKind, show_thinking: bool, theme: &Theme) -> El {
    let mut hints: Vec<(&[&str], &str)> = vec![(&["↑", "↓"], "Navigate"), (&["↵"], "Insert")];
    if show_thinking {
        hints.push((&["←", "→"], "Thinking"));
    } else if kind == CompletionKind::Model {
        hints.push((&[], ":level thinking"));
    }
    ui::hint_bar(hints, Some((&["Esc"], "Close")), true, theme).key("completion-footer")
}

/// The result rows as a [`PopupList`]: it builds only the mounted rows,
/// scrolls the highlighted one into view, and moves the highlight with the
/// pointer, while focus and typing stay in the draft.
fn list(
    kind: CompletionKind,
    title: &str,
    rows: Vec<PopupItem>,
    active: usize,
    theme: &Theme,
) -> El {
    let list = PopupList::new(COMPLETION_LIST, "")
        .label(title)
        .items(rows)
        .active(Some(active))
        .on_active(|desktop: &mut Desktop, index| {
            desktop.composer_completion_hover(index);
        })
        .on_choose(|desktop: &mut Desktop, id, tx| {
            let Ok(index) = id.parse() else {
                return;
            };
            let cursor = desktop.draft_cursor();
            desktop.composer_choose_completion(index, &cursor, tx);
        });
    ui::option_list(list, row_height(kind), MAX_LIST_HEIGHT, theme)
}

/// Every row of a kind shares one height, since the list is virtual: two
/// lines for commands, skills, threads, one for files and models.
const fn row_height(kind: CompletionKind) -> f32 {
    match kind {
        CompletionKind::File | CompletionKind::Model => S32,
        CompletionKind::Thread | CompletionKind::Slash | CompletionKind::Skill => 49.0,
    }
}

/// A result row, chosen by its index and read by `label`.
fn item(index: usize, label: impl Into<String>, body: El) -> PopupItem {
    PopupItem::new(index.to_string(), label).label_with(body)
}

fn file_row(index: usize, file: &FileSearchMatch, active: bool, theme: &Theme) -> PopupItem {
    let path = &file.path;
    let (dir, name) = match path.rsplit_once('/') {
        Some((dir, name)) if !name.is_empty() => (Some(dir), name),
        _ => (None, path.as_str()),
    };
    let is_dir = file.kind == FileSearchKind::Directory;
    let glyph = if is_dir {
        icon(&ui::FOLDER, ICON_MD).color(theme.info)
    } else {
        icon(ui::file_icon(path), ICON_MD).color(if active { theme.text } else { theme.muted })
    };

    let mut body = row()
        .w_full()
        .min_w(0.0)
        .grow(1.0)
        .gap(S8)
        .center_y()
        .child(glyph.a11y_hidden())
        .child(
            text(name)
                .font(theme.ui_medium)
                .color(theme.text_strong)
                .shrink()
                .min_w(0.0)
                .truncate(),
        );
    if let Some(dir) = dir {
        body = body.child(
            text(dir)
                .font(theme.small)
                .color(theme.muted)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .truncate(),
        );
    } else {
        body = body.child(spacer());
    }
    item(index, file.path.clone(), body)
}

#[expect(
    clippy::too_many_lines,
    reason = "one model row composes its identity, effort, and selection marks"
)]
fn model_row(
    index: usize,
    entry: &ModelEntry,
    active: bool,
    selected_thinking: Option<usize>,
    theme: &Theme,
) -> PopupItem {
    let harness_glyph = icon(ui::harness_icon(&entry.harness_id), ICON_MD)
        .color(if active {
            theme.delegated
        } else {
            theme.text_secondary
        })
        .a11y_hidden();

    let mut body = row()
        .w_full()
        .min_w(0.0)
        .grow(1.0)
        .gap(S8)
        .center_y()
        .child(harness_glyph)
        .child(
            text(&entry.model_label)
                .font(theme.ui_medium)
                .color(theme.text_strong)
                .shrink()
                .min_w(0.0)
                .truncate(),
        )
        .child(
            text(&entry.harness_name)
                .font(theme.small)
                .color(theme.muted)
                .shrink()
                .min_w(0.0)
                .truncate(),
        )
        .child(spacer());

    if !entry.thinking_levels.is_empty() {
        let active_level = selected_thinking.and_then(|i| entry.thinking_levels.get(i));
        let (label, fill, ink) = active_level.map_or_else(
            || {
                (
                    format!("{} levels", entry.thinking_levels.len()),
                    theme.chip_fill,
                    theme.faint,
                )
            },
            |level| {
                (
                    level.label.clone(),
                    ui::toggle_tint(theme.delegated, theme),
                    theme.delegated,
                )
            },
        );
        let badge = row()
            .key(format!("completion-levels-{index}"))
            .px(S6)
            .py(S2)
            .radius(RADIUS_XS)
            .fill(fill)
            .child(
                text(label)
                    .font(theme.micro_medium)
                    .color(ink)
                    .a11y_hidden(),
            );
        body = body.child(badge);
    }

    item(
        index,
        format!("{} {}", entry.model_label, entry.harness_name),
        body,
    )
}

fn thinking_bar(
    row_index: usize,
    entry: &ModelEntry,
    selected_thinking: Option<usize>,
    theme: &Theme,
) -> El {
    let mut bar = row()
        .key("completion-thinking-bar")
        .w_full()
        .h(THINKING_BAR_HEIGHT)
        .px(S10)
        .gap(S4)
        .center_y()
        .fill(theme.surface_recessed)
        .child(
            icon(&ui::BRAIN, ICON_SMALL)
                .color(theme.faint)
                .a11y_hidden(),
        );

    if entry.thinking_levels.is_empty() {
        return bar.child(
            text("No thinking levels")
                .font(theme.micro)
                .color(theme.faint),
        );
    }

    bar = bar.child(thinking_chip(
        row_index,
        None,
        "Default",
        selected_thinking.is_none(),
        theme,
    ));
    for (level_idx, level) in entry.thinking_levels.iter().enumerate() {
        bar = bar.child(thinking_chip(
            row_index,
            Some(level_idx),
            &level.label,
            selected_thinking == Some(level_idx),
            theme,
        ));
    }
    bar
}

fn thinking_chip(
    row_index: usize,
    thinking: Option<usize>,
    label: &str,
    selected: bool,
    theme: &Theme,
) -> El {
    let key = thinking.map_or_else(
        || "thinking-chip-default".to_owned(),
        |idx| format!("thinking-chip-{idx}"),
    );
    let ink = if selected {
        theme.delegated
    } else {
        theme.muted
    };
    let mut chip = row()
        .key(key)
        .role("button")
        .h(S24)
        .px(S6)
        .gap(S4)
        .center_y()
        .radius(RADIUS_XS)
        .preserve_focus_on_press(true)
        .child(
            text(label)
                .font(theme.small_medium)
                .color(ink)
                .a11y_hidden(),
        );
    chip = if selected {
        chip.fill(ui::toggle_tint(theme.delegated, theme))
    } else {
        chip.hover(theme.hover_wash).press(theme.pressed_wash)
    };
    chip.label(format!("Thinking: {label}"))
        .on_press_tx(move |desktop: &mut Desktop, tx| {
            let cursor = desktop.draft_cursor();
            desktop.composer_choose_completion_thinking(row_index, thinking, &cursor, tx);
        })
}

#[expect(
    clippy::too_many_lines,
    reason = "renders unified thread mention rows for both local and peer threads"
)]
#[expect(
    clippy::too_many_arguments,
    reason = "one mention row composes its dot, subtitle, badges, and age"
)]
fn thread_mention_row(
    model: &crate::state::Model,
    index: usize,
    entry: &ThreadMentionEntry,
    active: bool,
    now_ms: i64,
    theme: &Theme,
) -> PopupItem {
    let visual = match &entry.kind {
        ThreadMentionKind::Thread {
            shelf,
            status,
            attention,
            harness_id,
            project,
            ..
        } => {
            let color = if attention.is_some() {
                theme.warning
            } else if *status == ThreadStatus::Working {
                theme.accent
            } else if *shelf == Shelf::Settled {
                theme.faint
            } else {
                theme.muted
            };
            let badge = attention.map_or_else(
                || {
                    (*status == ThreadStatus::Working).then(|| {
                        Badge::new("Working")
                            .variant(BadgeVariant::Accent)
                            .build(&theme.kit)
                            .a11y_hidden()
                    })
                },
                |attn| {
                    let (word, variant) = match attn {
                        Attention::Question => ("Question", BadgeVariant::Accent),
                        Attention::Failure => ("Failed", BadgeVariant::Subtle),
                        Attention::Unread => ("Unread", BadgeVariant::Accent),
                    };
                    Some(
                        Badge::new(word)
                            .variant(variant)
                            .build(&theme.kit)
                            .a11y_hidden(),
                    )
                },
            );
            MentionVisual {
                dot_color: color,
                lead_glyph: ui::harness_icon(harness_id),
                subtitle: project.clone(),
                badge,
            }
        }
        ThreadMentionKind::ChildThread {
            status,
            environment,
            ..
        } => {
            let (color, word, variant) = match status {
                RunStatus::Running => (theme.delegated, "Running", BadgeVariant::Accent),
                RunStatus::Queued => (theme.warning, "Queued", BadgeVariant::Subtle),
                RunStatus::Completed => (theme.success, "Done", BadgeVariant::Neutral),
                RunStatus::Failed => (theme.danger, "Failed", BadgeVariant::Subtle),
                RunStatus::Interrupted => (theme.danger, "Interrupted", BadgeVariant::Subtle),
                RunStatus::Cancelled => (theme.faint, "Stopped", BadgeVariant::Subtle),
            };
            let sub = if model.is_local_env(environment) {
                Some("Subagent".to_owned())
            } else {
                Some(format!("Subagent · {environment}"))
            };
            MentionVisual {
                dot_color: color,
                lead_glyph: &ui::BOT,
                subtitle: sub,
                badge: Some(
                    Badge::new(word)
                        .variant(variant)
                        .build(&theme.kit)
                        .a11y_hidden(),
                ),
            }
        }
    };

    let age = (now_ms > 0)
        .then(|| viz_transcript::present::relative_age(entry.updated_at(), now_ms))
        .flatten();
    let mut meta = row().gap(S6).center_y();
    if let Some(sub) = visual.subtitle {
        meta = meta.child(text(sub).font(theme.micro).color(theme.muted).truncate());
    }
    meta = meta.child(
        text(&entry.short_id)
            .font(theme.mono_micro)
            .color(theme.faint),
    );

    let body = row()
        .w_full()
        .min_w(0.0)
        .grow(1.0)
        .gap(S8)
        .center_y()
        .child(
            row()
                .gap(S4)
                .center_y()
                .child(ui::dot(visual.dot_color))
                .child(
                    icon(visual.lead_glyph, ICON_MD)
                        .color(if active { theme.text } else { theme.muted })
                        .a11y_hidden(),
                ),
        )
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(1.0)
                .child(
                    text(&entry.title)
                        .font(theme.ui_medium)
                        .color(theme.text_strong)
                        .truncate(),
                )
                .child(meta),
        )
        .children(visual.badge)
        .children(age.map(|label| text(label).font(theme.micro).color(theme.faint)));

    item(index, entry.title.clone(), body)
}

fn slash_row(index: usize, entry: &SlashEntry, active: bool, theme: &Theme) -> PopupItem {
    let mut body = row()
        .w_full()
        .min_w(0.0)
        .grow(1.0)
        .gap(S8)
        .center_y()
        .child(
            icon(&ui::TERMINAL, ICON_MD)
                .color(if active { theme.text } else { theme.muted })
                .a11y_hidden(),
        )
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(1.0)
                .child(
                    row()
                        .gap(S6)
                        .center_y()
                        .child(
                            text(format!("/{}", entry.name))
                                .font(theme.ui_medium)
                                .color(theme.text_strong),
                        )
                        .children(entry.hint.as_deref().map(|hint| {
                            text(hint)
                                .font(theme.mono_micro)
                                .color(theme.faint)
                                .truncate()
                        })),
                )
                .child(
                    text(&entry.description)
                        .font(theme.small)
                        .color(theme.muted)
                        .truncate(),
                ),
        );
    if entry.command.is_some() {
        body = body.child(
            Badge::new("Built-in")
                .variant(BadgeVariant::Subtle)
                .build(&theme.kit)
                .a11y_hidden(),
        );
    }
    item(index, format!("/{}", entry.name), body)
}

fn skill_row(index: usize, entry: &SkillEntry, theme: &Theme) -> PopupItem {
    let body = row()
        .w_full()
        .min_w(0.0)
        .grow(1.0)
        .gap(S8)
        .center_y()
        .child(
            icon(&ui::SPARKLES, ICON_MD)
                .color(theme.steer)
                .a11y_hidden(),
        )
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(1.0)
                .child(
                    text(format!("${}", entry.name))
                        .font(theme.ui_medium)
                        .color(theme.text_strong)
                        .truncate(),
                )
                .child(
                    text(&entry.description)
                        .font(theme.small)
                        .color(theme.muted)
                        .truncate(),
                ),
        );
    item(index, format!("${}", entry.name), body)
}
