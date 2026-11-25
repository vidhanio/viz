//! Overhauled flat base16 completion surface anchored above the composer card
//! for `@` files, `^` models & thinking levels, `&` threads & tasks, `/`
//! commands, `$` skills, and `#` GitHub items.

use rune::{Color, El, ScrollFade, ScrollSpec, col, el, icon, row, spacer, text};
use rune_kit::{Badge, BadgeVariant, Placement, ScrollBar, ScrollBarStyle};
use viz_client::protocol::{
    Attention, FileSearchKind, FileSearchMatch, GitHubItemKind, Shelf, TaskStatus, ThreadStatus,
};

use crate::{
    app::Desktop,
    model::{
        CompletionKind, GitHubEntry, ModelEntry, SkillEntry, SlashEntry, ThreadMentionEntry,
        ThreadMentionKind, matching_commands, matching_files, matching_github, matching_models,
        matching_skills, matching_threads_and_tasks,
    },
    theme::{
        HAIRLINE, ICON_MD, ICON_SMALL, RADIUS_PILL, RADIUS_XS, S2, S4, S6, S8, S10, S12, S16, S24,
        Theme,
    },
    ui,
    update::{ComposerMsg, Msg},
};

/// Element key of the composer card the completion panel anchors to.
const ANCHOR: &str = "composer-card";
/// Element key of the completion list scroll viewport.
const SCROLL_KEY: &str = "composer-completion-scroll";
/// Nominal width of the completion panel in points.
const WIDTH: f32 = 468.0;
/// Maximum height of the scrollable result list in points.
const MAX_LIST_HEIGHT: f32 = 316.0;

const MINUTE_MS: i64 = 60_000;
const HOUR_MS: i64 = 60 * MINUTE_MS;
const DAY_MS: i64 = 24 * HOUR_MS;

/// Mounts the completion surface into `layer` while the draft field holds an
/// active `@`, `^`, `&`, `/`, `$`, or `#` token.
#[expect(
    clippy::too_many_lines,
    reason = "single exhaustive dispatcher across all six completion trigger kinds"
)]
pub(super) fn popup(s: &Desktop, t: &Theme, layer: &mut Vec<El>) {
    let m = &s.model;
    let completion = &m.composer.completion;
    let Some(token) = completion
        .token
        .as_ref()
        .filter(|_| !completion.dismissed && s.widgets.draft.focused)
    else {
        return;
    };

    let mut thinking_hint = false;
    let mut loading = false;
    let (sigil, sigil_color, title, rows, empty): (&str, Color, &str, Vec<El>, &str) =
        match token.kind {
            CompletionKind::File => {
                let files = matching_files(m, &token.query);
                let active = completion.highlighted.min(files.len().saturating_sub(1));
                let empty = match &completion.files {
                    None if m.selection.selected.is_some() || m.project_path().is_some() => {
                        loading = true;
                        "Searching workspace files…"
                    }
                    Some(Err(_)) => "File search failed.",
                    _ => "No matching files or folders.",
                };
                let rows = files
                    .iter()
                    .enumerate()
                    .map(|(idx, file)| file_row(idx, file, idx == active, t))
                    .collect();
                ("@", t.info, "Files", rows, empty)
            }
            CompletionKind::Model => {
                let models = matching_models(m, &token.query);
                let active = completion.highlighted.min(models.len().saturating_sub(1));
                thinking_hint = models
                    .get(active)
                    .is_some_and(|entry| !entry.thinking_levels.is_empty());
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
                        model_row(idx, entry, is_active, selected_thinking, t)
                    })
                    .collect();
                (
                    "^",
                    t.delegated,
                    "Models & thinking",
                    rows,
                    "No matching models across configured harnesses.",
                )
            }
            CompletionKind::Thread => {
                let items = matching_threads_and_tasks(m, &token.query);
                let active = completion.highlighted.min(items.len().saturating_sub(1));
                let now = m.disclosure.tool_clock;
                let rows = items
                    .iter()
                    .enumerate()
                    .map(|(idx, entry)| thread_mention_row(idx, entry, idx == active, now, t))
                    .collect();
                (
                    "&",
                    t.accent_text,
                    "Threads & tasks",
                    rows,
                    "No matching threads or delegated tasks.",
                )
            }
            CompletionKind::Slash => {
                let commands = matching_commands(m, &token.query, token.range.start == 0);
                let active = completion.highlighted.min(commands.len().saturating_sub(1));
                let rows = commands
                    .iter()
                    .enumerate()
                    .map(|(idx, entry)| slash_row(idx, entry, idx == active, t))
                    .collect();
                (
                    "/",
                    t.text_secondary,
                    "Commands",
                    rows,
                    "No matching commands.",
                )
            }
            CompletionKind::Skill => {
                let skills = matching_skills(m, &token.query);
                let active = completion.highlighted.min(skills.len().saturating_sub(1));
                let rows = skills
                    .iter()
                    .enumerate()
                    .map(|(idx, entry)| skill_row(idx, entry, idx == active, t))
                    .collect();
                (
                    "$",
                    t.steer,
                    "Skills",
                    rows,
                    "No skills found. Try / to browse commands.",
                )
            }
            CompletionKind::PullRequest => {
                let items = matching_github(m, &token.query);
                let active = completion.highlighted.min(items.len().saturating_sub(1));
                let empty = match &completion.github {
                    None if m.project().is_some_and(|p| p.git) => {
                        loading = true;
                        "Searching pull requests & issues…"
                    }
                    Some(Err(_)) => "GitHub search unavailable.",
                    _ => "No matching pull requests or issues.",
                };
                let rows = items
                    .iter()
                    .enumerate()
                    .map(|(idx, entry)| github_row(idx, entry, idx == active, t))
                    .collect();
                ("#", t.success, "GitHub", rows, empty)
            }
        };

    let width = WIDTH.min((m.panels.window_width - S24).max(280.0));
    let count = rows.len();

    let header = header_bar(sigil, sigil_color, title, count, loading, t);
    let body = if rows.is_empty() {
        empty_body(empty, loading, t)
    } else {
        let list = col()
            .key("composer-completion-list")
            .role("listbox")
            .label(title)
            .w_full()
            .padding(ui::MENU_INSET)
            .gap(S2)
            .instant_changes()
            .children(rows);
        col()
            .key(SCROLL_KEY)
            .w_full()
            .max_h(MAX_LIST_HEIGHT)
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .scroll_fade(ScrollFade::strength(S16).linear())
            .scroll_margin(S8)
            .child(list)
            .scroll_bar_styled(ScrollBarStyle::scroll_view(&t.overlay))
    };

    let footer = footer_hints(thinking_hint, token.kind == CompletionKind::Model, t);
    let frame = ui::popover_frame("composer-completion", width, t)
        .child(header)
        .child(ui::rule(t))
        .child(body)
        .child(ui::rule(t))
        .child(footer);

    layer.push(rune_kit::popover::anchored(
        &t.overlay,
        frame,
        ANCHOR,
        Placement::TopStart,
        S6,
    ));
}

fn header_bar(
    sigil: &str,
    sigil_color: Color,
    title: &str,
    count: usize,
    loading: bool,
    t: &Theme,
) -> El {
    let badge_bg = sigil_color.alpha(if t.k.dark { 0.16 } else { 0.12 });
    let mut bar = row()
        .key("completion-header")
        .w_full()
        .h(32.0)
        .px(S10)
        .gap(S8)
        .center_y()
        .fill(t.surface_recessed)
        .child(
            row()
                .min_w(18.0)
                .h(18.0)
                .px(S4)
                .center()
                .radius(RADIUS_XS)
                .fill(badge_bg)
                .child(text(sigil).font(t.mono_micro).color(sigil_color))
                .a11y_hidden(),
        )
        .child(text(title).font(t.small_medium).color(t.text_strong))
        .child(spacer());

    if loading {
        bar = bar.child(ui::radar(ICON_SMALL, t.muted, t));
    } else if count > 0 {
        let summary = if count == 1 {
            "1 match".to_owned()
        } else {
            format!("{count} matches")
        };
        bar = bar.child(text(summary).font(t.micro).color(t.faint));
    }
    bar
}

fn empty_body(message: &str, loading: bool, t: &Theme) -> El {
    let mut content = row()
        .key("completion-empty")
        .w_full()
        .px(S12)
        .py(S16)
        .gap(S8)
        .center();
    if loading {
        content = content.child(ui::radar(ICON_SMALL, t.muted, t));
    }
    content.child(text(message).font(t.small).color(t.muted))
}

fn footer_hints(show_thinking: bool, is_model_mode: bool, t: &Theme) -> El {
    let mut bar = row()
        .key("completion-footer")
        .w_full()
        .px(S10)
        .py(S6)
        .gap(S10)
        .center_y()
        .fill(t.surface_recessed)
        .child(key_hint("↑↓", "navigate", t))
        .child(key_hint("↵", "insert", t));
    if show_thinking {
        bar = bar.child(key_hint("←→", "thinking", t));
    } else if is_model_mode {
        bar = bar.child(key_hint(":level", "thinking", t));
    }
    bar.child(spacer()).child(key_hint("Esc", "close", t))
}

fn key_hint(keys: &str, action: &str, t: &Theme) -> El {
    row()
        .gap(S4)
        .center_y()
        .child(
            text(keys)
                .font(t.mono_micro)
                .color(t.text_secondary)
                .px(S4)
                .py(1.0)
                .radius(RADIUS_XS)
                .fill(t.chip_fill),
        )
        .child(text(action).font(t.micro).color(t.faint))
}

fn row_shell(index: usize, active: bool, accent: Color, content: El, t: &Theme) -> El {
    let indicator = el()
        .w(2.0)
        .h(14.0)
        .radius(RADIUS_PILL)
        .fill(if active { accent } else { Color::TRANSPARENT })
        .a11y_hidden();

    row()
        .key(format!("completion-row-{index}"))
        .role("option")
        .w_full()
        .min_w(0.0)
        .px(S6)
        .py(S6)
        .gap(S6)
        .center_y()
        .radius(RADIUS_XS)
        .fill(if active {
            t.selected
        } else {
            Color::TRANSPARENT
        })
        .hover(t.hover_wash)
        .on_hover(move |s: &mut Desktop| {
            s.dispatch_local(Msg::Composer(ComposerMsg::CompletionHover(index)));
        })
        .on_press_tx(move |s: &mut Desktop, tx| {
            let cursor = s.draft_cursor();
            s.dispatch(
                Msg::Composer(ComposerMsg::ChooseCompletion { index, cursor }),
                tx,
            );
        })
        .child(indicator)
        .child(content)
}

fn file_row(index: usize, file: &FileSearchMatch, active: bool, t: &Theme) -> El {
    let path = &file.path;
    let (dir, name) = match path.rsplit_once('/') {
        Some((dir, name)) if !name.is_empty() => (Some(dir), name),
        _ => (None, path.as_str()),
    };
    let is_dir = file.kind == FileSearchKind::Directory;
    let glyph = if is_dir {
        icon(&ui::FOLDER, ICON_MD).color(t.info)
    } else {
        icon(rune_kit::file_icon(path), ICON_MD).color(if active { t.text } else { t.muted })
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
                .font(t.ui_medium)
                .color(t.text_strong)
                .shrink()
                .min_w(0.0)
                .truncate(),
        );
    if let Some(dir) = dir {
        body = body.child(
            text(dir)
                .font(t.small)
                .color(t.muted)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .truncate(),
        );
    } else {
        body = body.child(spacer());
    }
    if is_dir {
        body = body.child(
            Badge::new("Dir")
                .variant(BadgeVariant::Subtle)
                .build(&t.k)
                .a11y_hidden(),
        );
    }
    row_shell(index, active, t.info, body, t)
}

fn model_row(
    index: usize,
    entry: &ModelEntry,
    active: bool,
    selected_thinking: Option<usize>,
    t: &Theme,
) -> El {
    let harness_glyph = icon(ui::harness_icon(&entry.harness_id), ICON_MD)
        .color(if active {
            t.delegated
        } else {
            t.text_secondary
        })
        .a11y_hidden();

    let mut header = row()
        .w_full()
        .min_w(0.0)
        .gap(S8)
        .center_y()
        .child(harness_glyph)
        .child(
            text(&entry.model_label)
                .font(t.ui_medium)
                .color(t.text_strong)
                .shrink()
                .min_w(0.0)
                .truncate(),
        )
        .child(
            text(&entry.harness_name)
                .font(t.small)
                .color(t.muted)
                .shrink()
                .min_w(0.0)
                .truncate(),
        )
        .child(spacer());

    if entry.is_current {
        header = header.child(
            Badge::new("Current")
                .variant(BadgeVariant::Accent)
                .build(&t.k)
                .a11y_hidden(),
        );
    }
    if !active && !entry.thinking_levels.is_empty() {
        let count_text = selected_thinking
            .and_then(|i| entry.thinking_levels.get(i))
            .map_or_else(
                || format!("{} levels", entry.thinking_levels.len()),
                |level| level.label.clone(),
            );
        header = header.child(
            text(count_text)
                .font(t.micro)
                .color(t.faint)
                .px(S6)
                .py(S2)
                .radius(RADIUS_XS)
                .fill(t.chip_fill),
        );
    }

    let mut content = col().w_full().min_w(0.0).grow(1.0).gap(S6).child(header);

    if active && !entry.thinking_levels.is_empty() {
        let mut chips = row()
            .key(format!("completion-thinking-{index}"))
            .w_full()
            .pl(ICON_MD + S8)
            .gap(S4)
            .center_y()
            .child(icon(&ui::BRAIN, ICON_SMALL).color(t.faint).a11y_hidden())
            .child(thinking_chip(
                index,
                None,
                "Default",
                selected_thinking.is_none(),
                t,
            ));

        for (level_idx, level) in entry.thinking_levels.iter().enumerate() {
            chips = chips.child(thinking_chip(
                index,
                Some(level_idx),
                &level.label,
                selected_thinking == Some(level_idx),
                t,
            ));
        }
        content = content.child(chips);
    }

    row_shell(index, active, t.delegated, content, t)
}

fn thinking_chip(
    row_index: usize,
    thinking: Option<usize>,
    label: &str,
    selected: bool,
    t: &Theme,
) -> El {
    let fill = if selected {
        t.delegated.alpha(if t.k.dark { 0.22 } else { 0.15 })
    } else {
        t.chip_fill
    };
    let border = if selected {
        t.delegated.alpha(if t.k.dark { 0.50 } else { 0.40 })
    } else {
        t.hairline
    };
    let ink = if selected { t.delegated } else { t.muted };
    let key = thinking.map_or_else(
        || format!("thinking-chip-{row_index}-default"),
        |idx| format!("thinking-chip-{row_index}-{idx}"),
    );
    row()
        .key(key)
        .role("button")
        .label(format!("Thinking: {label}"))
        .px(S6)
        .py(S2)
        .radius(RADIUS_XS)
        .fill(fill)
        .border(HAIRLINE, border)
        .hover(t.hover_wash)
        .on_press_tx(move |s: &mut Desktop, tx| {
            let cursor = s.draft_cursor();
            s.dispatch(
                Msg::Composer(ComposerMsg::ChooseCompletionThinking {
                    index: row_index,
                    thinking,
                    cursor,
                }),
                tx,
            );
        })
        .child(text(label).font(t.micro_medium).color(ink).a11y_hidden())
}

#[expect(
    clippy::too_many_lines,
    reason = "renders unified thread and delegated-task mention rows"
)]
fn thread_mention_row(
    index: usize,
    entry: &ThreadMentionEntry,
    active: bool,
    now_ms: i64,
    t: &Theme,
) -> El {
    let (dot_color, lead_glyph, subtitle, badge_el): (
        Color,
        &'static rune::Icon,
        Option<String>,
        Option<El>,
    ) = match &entry.kind {
        ThreadMentionKind::Thread {
            shelf,
            status,
            attention,
            harness_id,
            project,
            ..
        } => {
            let color = if attention.is_some() {
                t.warning
            } else if *status == ThreadStatus::Working {
                t.accent
            } else if *shelf == Shelf::Settled {
                t.faint
            } else {
                t.muted
            };
            let badge = attention.map_or_else(
                || {
                    (*status == ThreadStatus::Working).then(|| {
                        Badge::new("Working")
                            .variant(BadgeVariant::Accent)
                            .build(&t.k)
                            .a11y_hidden()
                    })
                },
                |attn| {
                    let (word, variant) = match attn {
                        Attention::Approval => ("Approval", BadgeVariant::Accent),
                        Attention::Question => ("Question", BadgeVariant::Accent),
                        Attention::Failure => ("Failed", BadgeVariant::Subtle),
                        Attention::Unread => ("Unread", BadgeVariant::Accent),
                    };
                    Some(Badge::new(word).variant(variant).build(&t.k).a11y_hidden())
                },
            );
            (color, ui::harness_icon(harness_id), project.clone(), badge)
        }
        ThreadMentionKind::Task {
            status,
            environment,
            ..
        } => {
            let (color, word, variant) = match status {
                TaskStatus::Running => (t.delegated, "Running", BadgeVariant::Accent),
                TaskStatus::Queued => (t.warning, "Queued", BadgeVariant::Subtle),
                TaskStatus::Completed => (t.success, "Done", BadgeVariant::Neutral),
                TaskStatus::Failed => (t.danger, "Failed", BadgeVariant::Subtle),
                TaskStatus::Cancelled => (t.faint, "Stopped", BadgeVariant::Subtle),
            };
            let sub = if environment == "local" {
                Some("Task".to_owned())
            } else {
                Some(format!("Task · {environment}"))
            };
            (
                color,
                &ui::BOT,
                sub,
                Some(Badge::new(word).variant(variant).build(&t.k).a11y_hidden()),
            )
        }
    };

    let age = format_short_age(entry.updated_at(), now_ms);
    let mut meta = row().gap(S6).center_y();
    if let Some(sub) = subtitle {
        meta = meta.child(text(sub).font(t.micro).color(t.muted).truncate());
    }
    meta = meta.child(text(&entry.short_id).font(t.mono_micro).color(t.faint));

    let body = row()
        .w_full()
        .min_w(0.0)
        .grow(1.0)
        .gap(S8)
        .center_y()
        .child(
            row().gap(S4).center_y().child(ui::dot(dot_color)).child(
                icon(lead_glyph, ICON_MD)
                    .color(if active { t.text } else { t.muted })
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
                        .font(t.ui_medium)
                        .color(t.text_strong)
                        .truncate(),
                )
                .child(meta),
        )
        .children(badge_el)
        .children(age.map(|label| text(label).font(t.micro).color(t.faint)));

    row_shell(index, active, t.accent, body, t)
}

fn slash_row(index: usize, entry: &SlashEntry, active: bool, t: &Theme) -> El {
    let mut body =
        row()
            .w_full()
            .min_w(0.0)
            .grow(1.0)
            .gap(S8)
            .center_y()
            .child(
                icon(&ui::TERMINAL, ICON_MD)
                    .color(if active { t.text } else { t.muted })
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
                                    .font(t.ui_medium)
                                    .color(t.text_strong),
                            )
                            .children(entry.hint.as_deref().map(|hint| {
                                text(hint).font(t.mono_micro).color(t.faint).truncate()
                            })),
                    )
                    .child(
                        text(&entry.description)
                            .font(t.small)
                            .color(t.muted)
                            .truncate(),
                    ),
            );
    if entry.builtin.is_some() {
        body = body.child(
            Badge::new("Built-in")
                .variant(BadgeVariant::Subtle)
                .build(&t.k)
                .a11y_hidden(),
        );
    }
    row_shell(index, active, t.text_secondary, body, t)
}

fn skill_row(index: usize, entry: &SkillEntry, active: bool, t: &Theme) -> El {
    let body = row()
        .w_full()
        .min_w(0.0)
        .grow(1.0)
        .gap(S8)
        .center_y()
        .child(icon(&ui::SPARKLES, ICON_MD).color(t.steer).a11y_hidden())
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(1.0)
                .child(
                    text(format!("${}", entry.name))
                        .font(t.ui_medium)
                        .color(t.text_strong)
                        .truncate(),
                )
                .child(
                    text(&entry.description)
                        .font(t.small)
                        .color(t.muted)
                        .truncate(),
                ),
        )
        .child(
            Badge::new(entry.origin.label())
                .variant(BadgeVariant::Subtle)
                .build(&t.k)
                .a11y_hidden(),
        );
    row_shell(index, active, t.steer, body, t)
}

fn github_row(index: usize, entry: &GitHubEntry, active: bool, t: &Theme) -> El {
    let item = &entry.item;
    let state_lower = item.state.to_ascii_lowercase();
    let (mark, color) = match (item.kind, state_lower.as_str()) {
        (GitHubItemKind::PullRequest, "merged") => (&ui::GIT_MERGE, t.delegated),
        (GitHubItemKind::PullRequest, "draft") => (&ui::PR_DRAFT, t.muted),
        (GitHubItemKind::PullRequest, "closed") => (&ui::PR_CLOSED, t.danger),
        (GitHubItemKind::PullRequest, _) => (&ui::PR_OPEN, t.success),
        (GitHubItemKind::Issue, "closed") => (&ui::CIRCLE_CHECK, t.delegated),
        (GitHubItemKind::Issue, _) => (&ui::CIRCLE_DOT, t.success),
    };
    let badge = if entry.linked {
        Badge::new("Linked").variant(BadgeVariant::Accent)
    } else {
        Badge::new(item.state.as_str()).variant(BadgeVariant::Subtle)
    };
    let body = row()
        .w_full()
        .min_w(0.0)
        .grow(1.0)
        .gap(S8)
        .center_y()
        .child(icon(mark, ICON_MD).color(color).a11y_hidden())
        .child(
            text(format!("#{}", item.number))
                .font(t.mono_small)
                .color(t.muted),
        )
        .child(
            text(&item.title)
                .font(t.ui_medium)
                .color(t.text_strong)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .truncate(),
        )
        .child(badge.build(&t.k).a11y_hidden());
    row_shell(index, active, color, body, t)
}

fn format_short_age(updated_at: i64, now_ms: i64) -> Option<String> {
    if updated_at <= 0 || now_ms <= 0 {
        return None;
    }
    let elapsed = now_ms.saturating_sub(updated_at).max(0);
    Some(if elapsed < MINUTE_MS {
        "now".to_owned()
    } else if elapsed < HOUR_MS {
        format!("{}m", elapsed / MINUTE_MS)
    } else if elapsed < DAY_MS {
        format!("{}h", elapsed / HOUR_MS)
    } else {
        format!("{}d", elapsed / DAY_MS)
    })
}
