//! Classic Git source-control changes tree panel (Merge Conflicts, Staged
//! Changes, and Unstaged Changes) with compacted folders, Material filetype
//! icons, status marks, per-file diff stats, and click-to-preview.

use std::path::Path;

use rune::{Color, El, Tx, col, el, icon, row, text};
use rune_kit::{FileNode, FileTree, IconButtonVariant, TreeModel};
use viz_client::protocol::{GitChangesFile, GitFileKind, GitLineStats};

use super::collapsible_section;
use crate::{
    app::Desktop,
    theme::{HAIRLINE, ICON_MD, ICON_SMALL, RADIUS_SM, S2, S4, S6, S8, S12, S24, Size, Theme},
    ui,
};

#[derive(Clone)]
struct TreeFile {
    display_path: String,
    open_path: String,
    previous_path: Option<String>,
    kind: GitFileKind,
    stats: Option<GitLineStats>,
}

/// Renders the classic Git changes tree section for threads in a Git project.
#[expect(
    clippy::too_many_lines,
    reason = "the changes inspector section composes its summary and file groups"
)]
pub(super) fn section(desktop: &Desktop, theme: &Theme) -> Option<El> {
    let project = desktop.model.project()?;
    if !project.git {
        return None;
    }

    let Some(status) = desktop.model.git.status.as_ref() else {
        return Some(loading_section(desktop, theme));
    };

    let changes = &status.changes;
    let checkout = status.checkout.as_str();
    let groups = [
        ChangeGroupSpec::new(
            "inspector-git-conflicts",
            "Merge Conflicts",
            true,
            collect_files(
                checkout,
                changes
                    .unstaged
                    .iter()
                    .filter(|file| file.kind == GitFileKind::Conflicted),
            ),
        ),
        ChangeGroupSpec::new(
            "inspector-git-staged",
            "Staged Changes",
            false,
            collect_files(checkout, changes.staged.iter()),
        ),
        ChangeGroupSpec::new(
            "inspector-git-unstaged",
            "Unstaged Changes",
            false,
            collect_files(
                checkout,
                changes
                    .unstaged
                    .iter()
                    .filter(|file| file.kind != GitFileKind::Conflicted),
            ),
        ),
    ];

    let total_files: usize = groups.iter().map(|group| group.files.len()).sum();
    let mut folder_keys = Vec::new();
    for group in &groups {
        if let Some(tree) = &group.tree {
            collect_folder_keys(tree, None, group.prefix, &mut folder_keys);
        }
    }

    let trailing = section_trailing(desktop, total_files, changes.stats, folder_keys, theme);
    let mut body = Vec::new();
    if total_files == 0 {
        body.push(
            row()
                .key("inspector-git-clean")
                .w_full()
                .px(S8)
                .py(S6)
                .gap(S6)
                .center_y()
                .child(
                    icon(&ui::CIRCLE_CHECK, ICON_MD)
                        .color(theme.faint)
                        .a11y_hidden(),
                )
                .child(
                    text("Working tree clean")
                        .font(theme.small)
                        .color(theme.muted),
                ),
        );
    } else {
        for group in &groups {
            if let Some(tree) = &group.tree {
                body.push(change_group(desktop, group, tree, theme));
            }
        }
    }

    if changes.incomplete {
        body.push(
            text("Some files or line counts were omitted")
                .font(theme.small)
                .color(theme.muted)
                .px(S8)
                .py(S4),
        );
    }

    Some(collapsible_section(
        desktop,
        "inspector-changes",
        "Changes",
        true,
        trailing,
        body,
        theme,
    ))
}

fn loading_section(desktop: &Desktop, theme: &Theme) -> El {
    let loading = row()
        .key("inspector-git-loading")
        .w_full()
        .px(S8)
        .py(S6)
        .gap(S6)
        .center_y()
        .child(ui::spinner(theme))
        .child(
            text("Checking status…")
                .font(theme.small)
                .color(theme.muted),
        );
    collapsible_section(
        desktop,
        "inspector-changes",
        "Changes",
        true,
        None,
        [loading],
        theme,
    )
}

struct ChangeGroupSpec {
    prefix: &'static str,
    title: &'static str,
    danger: bool,
    files: Vec<TreeFile>,
    tree: Option<TreeModel<FileNode<TreeFile>>>,
}

impl ChangeGroupSpec {
    fn new(prefix: &'static str, title: &'static str, danger: bool, files: Vec<TreeFile>) -> Self {
        let tree = (!files.is_empty()).then(|| build_tree(prefix, &files));
        Self {
            prefix,
            title,
            danger,
            files,
            tree,
        }
    }
}

fn section_trailing(
    desktop: &Desktop,
    total_files: usize,
    stats: GitLineStats,
    folder_keys: Vec<String>,
    theme: &Theme,
) -> Option<El> {
    let has_stats = stats.added > 0 || stats.removed > 0;
    let has_folders = !folder_keys.is_empty();
    if total_files == 0 && !has_stats && !has_folders {
        return None;
    }

    let mut strip = row().gap(S6).center_y().pr(S2);
    if has_stats {
        let added = u32::try_from(stats.added).unwrap_or(u32::MAX);
        let removed = u32::try_from(stats.removed).unwrap_or(u32::MAX);
        strip = strip.child(ui::diff_stat(added, removed, theme));
    }
    if total_files > 0 {
        strip = strip.child(
            text(total_files.to_string())
                .key("file-count")
                .font(theme.mono_micro)
                .color(theme.faint),
        );
    }
    if has_folders {
        let all_open = folder_keys
            .iter()
            .all(|key| desktop.model.is_fold_open(key, true));
        let next_expand = !all_open;
        strip = strip.child(
            rune_kit::IconButton::new(if all_open {
                &ui::MINIMIZE2
            } else {
                &ui::FOLDER_TREE
            })
            .help(if all_open {
                "Collapse all folders"
            } else {
                "Expand all folders"
            })
            .variant(IconButtonVariant::GhostMuted)
            .control_size(Size::Micro.kit())
            .on_press_tx(move |desktop: &mut Desktop, tx: &mut Tx| {
                desktop.timeline_toggle_changed_folders(folder_keys.clone(), next_expand, tx);
            })
            .build(&theme.kit)
            .key("inspector-git-toggle-folders"),
        );
    }
    Some(strip)
}

fn collect_files<'a>(
    checkout: &str,
    files: impl Iterator<Item = &'a GitChangesFile>,
) -> Vec<TreeFile> {
    files
        .filter_map(|file| {
            let display_path = file.new_path.as_ref().or(file.old_path.as_ref())?.clone();
            let previous_path = file
                .old_path
                .as_ref()
                .filter(|old| old.as_str() != display_path.as_str())
                .cloned();
            let open_path = if Path::new(&display_path).is_absolute() || checkout.is_empty() {
                display_path.clone()
            } else {
                Path::new(checkout)
                    .join(&display_path)
                    .to_string_lossy()
                    .into_owned()
            };
            Some(TreeFile {
                display_path,
                open_path,
                previous_path,
                kind: file.kind,
                stats: file.stats,
            })
        })
        .collect()
}

fn build_tree(group_key: &str, files: &[TreeFile]) -> TreeModel<FileNode<TreeFile>> {
    FileTree::new()
        .compact_folders(true)
        .dirs_first(true)
        .key(format!("git-{group_key}"))
        .build(
            files
                .iter()
                .map(|file| (file.display_path.as_str(), file.clone())),
        )
}

#[expect(
    clippy::too_many_lines,
    reason = "one change group composes its header, files, and diff affordances"
)]
fn change_group(
    desktop: &Desktop,
    group: &ChangeGroupSpec,
    tree: &TreeModel<FileNode<TreeFile>>,
    theme: &Theme,
) -> El {
    let prefix = group.prefix;
    let title = group.title;
    let danger = group.danger;
    let files = &group.files;
    let fold_key = format!("{prefix}-group");
    let open = desktop.model.is_fold_open(&fold_key, true);
    let toggle_key = fold_key;
    let (group_added, group_removed) =
        files.iter().fold((0_u32, 0_u32), |(added, removed), file| {
            let Some(stats) = file.stats else {
                return (added, removed);
            };
            (
                added.saturating_add(u32::try_from(stats.added).unwrap_or(u32::MAX)),
                removed.saturating_add(u32::try_from(stats.removed).unwrap_or(u32::MAX)),
            )
        });

    let header = ui::disclosure(
        row()
            .key(format!("{prefix}-group-header"))
            .w_full()
            .h(S24)
            .px(S6)
            .gap(S4)
            .center_y()
            .radius(RADIUS_SM),
        open,
        theme,
    )
    .label(format!("{title} ({})", files.len()))
    .on_press_tx(move |desktop: &mut Desktop, tx: &mut Tx| {
        desktop.timeline_toggle_fold(&toggle_key, true, None, Some(tx));
    })
    .child(ui::disclosure_chevron(open, ICON_SMALL, theme))
    .child(
        text(title)
            .font(theme.small_medium)
            .color(if danger {
                theme.danger
            } else {
                theme.text_secondary
            })
            .group_color(if danger { theme.danger } else { theme.text })
            .truncate()
            .shrink()
            .min_w(0.0),
    )
    .child(el().grow(1.0).min_w(0.0).a11y_hidden())
    .children(
        (group_added > 0 || group_removed > 0)
            .then(|| ui::diff_stat(group_added, group_removed, theme)),
    )
    .child(
        text(files.len().to_string())
            .key("file-count")
            .font(theme.mono_micro)
            .color(if danger { theme.danger } else { theme.faint })
            .ml(S4),
    );

    let mut block = col()
        .key(format!("{prefix}-block"))
        .w_full()
        .gap(S2)
        .child(header);
    if open {
        let mut rows = Vec::new();
        render_branch(desktop, tree, None, 0, prefix, &mut rows, theme);
        block = block.child(
            col()
                .key(format!("{prefix}-rows"))
                .w_full()
                .gap(S2)
                .children(rows),
        );
    }
    block
}

fn collect_folder_keys(
    tree: &TreeModel<FileNode<TreeFile>>,
    parent: Option<&str>,
    prefix: &str,
    out: &mut Vec<String>,
) {
    for id in tree.children(parent) {
        if let Some(node) = tree.get(id)
            && node.dir
        {
            out.push(format!("{prefix}-dir-{}", node.path));
            collect_folder_keys(tree, Some(id), prefix, out);
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "one branch block renders its commit, files, and expansion state"
)]
fn render_branch(
    desktop: &Desktop,
    tree: &TreeModel<FileNode<TreeFile>>,
    parent: Option<&str>,
    depth: u32,
    prefix: &str,
    out: &mut Vec<El>,
    theme: &Theme,
) {
    #[expect(
        clippy::cast_precision_loss,
        reason = "tree depth stays well under 64 levels"
    )]
    let indent = (depth as f32).mul_add(S12, S8);

    for id in tree.children(parent) {
        let Some(node) = tree.get(id) else {
            continue;
        };
        if node.dir {
            let fold_key = format!("{prefix}-dir-{}", node.path);
            let open = desktop.model.is_fold_open(&fold_key, true);
            out.push(folder_row(node, fold_key, open, indent, theme));
            if open {
                render_branch(desktop, tree, Some(id), depth + 1, prefix, out, theme);
            }
        } else if let Some(file) = &node.data {
            out.push(file_row(node, file, prefix, indent, theme));
        }
    }
}

fn folder_row(
    node: &FileNode<TreeFile>,
    fold_key: String,
    open: bool,
    indent: f32,
    theme: &Theme,
) -> El {
    let row_key = format!("{fold_key}-row");
    let anchor = row_key.clone();
    let toggle_key = fold_key;
    let base = row()
        .key(row_key)
        .w_full()
        .min_h(S24)
        .pl(indent)
        .pr(S6)
        .py(S2)
        .gap(S6)
        .center_y()
        .radius(RADIUS_SM);
    ui::disclosure(base, open, theme)
        .label(format!("Folder {}", node.name))
        .on_press_tx(move |desktop: &mut Desktop, tx: &mut Tx| {
            desktop.timeline_toggle_fold(&toggle_key, true, Some(anchor.clone()), Some(tx));
        })
        .child(ui::disclosure_chevron(open, ICON_SMALL, theme))
        .child(
            icon(if open { &ui::FOLDER_OPEN } else { &ui::FOLDER }, ICON_MD)
                .color(theme.muted)
                .group_color(theme.text)
                .a11y_hidden(),
        )
        .child(
            text(&node.name)
                .font(theme.mono_small)
                .color(theme.muted)
                .group_color(theme.text)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .truncate()
                .help_when_truncated(&node.path),
        )
}

#[expect(
    clippy::too_many_lines,
    reason = "one file row composes its icon, path, badges, and hover actions"
)]
fn file_row(
    node: &FileNode<TreeFile>,
    file: &TreeFile,
    prefix: &str,
    indent: f32,
    theme: &Theme,
) -> El {
    let (badge, badge_color) = status_mark(file.kind, theme);
    let deleted = file.kind == GitFileKind::Deleted;
    let name_color = match file.kind {
        GitFileKind::Deleted => theme.muted,
        GitFileKind::Conflicted => theme.danger,
        GitFileKind::Added
        | GitFileKind::Modified
        | GitFileKind::Renamed
        | GitFileKind::Copied
        | GitFileKind::TypeChanged
        | GitFileKind::Untracked
        | GitFileKind::Other => theme.text,
    };
    let tooltip = file.previous_path.as_ref().map_or_else(
        || file.display_path.clone(),
        |old| format!("{old} → {}", file.display_path),
    );

    let mut item = row()
        .key(format!("{prefix}-file-{}", file.display_path))
        .w_full()
        .min_h(S24)
        .pl(indent + S8)
        .pr(S6)
        .py(S2)
        .gap(S6)
        .center_y()
        .radius(RADIUS_SM);

    if deleted {
        item = item.label(format!("{} (deleted)", file.display_path));
    } else {
        let open_path = file.open_path.clone();
        item = item
            .role("button")
            .label(format!("Preview {}", file.display_path))
            .hover(theme.hover_wash)
            .press(theme.pressed_wash)
            .hover_group()
            .focusable(true)
            .focus_ring(HAIRLINE, -HAIRLINE, theme.accent)
            .on_press_tx(move |desktop: &mut Desktop, tx: &mut Tx| {
                desktop.timeline_open_file_preview(open_path.clone(), None, tx);
            });
    }

    let stat = file.stats.and_then(|stats| {
        (stats.added > 0 || stats.removed > 0).then(|| {
            let added = u32::try_from(stats.added).unwrap_or(u32::MAX);
            let removed = u32::try_from(stats.removed).unwrap_or(u32::MAX);
            ui::diff_stat(added, removed, theme)
        })
    });

    item.child(
        icon(ui::file_icon(&node.name), ICON_MD)
            .color(theme.muted)
            .a11y_hidden(),
    )
    .child(
        text(&node.name)
            .font(theme.mono_small)
            .color(name_color)
            .grow(1.0)
            .shrink()
            .min_w(0.0)
            .truncate()
            .help(&tooltip),
    )
    .children(stat)
    .child(
        row()
            .key("status")
            .w(S12)
            .justify_end()
            .a11y_hidden()
            .child(text(badge).font(theme.mono_micro).color(badge_color)),
    )
}

const fn status_mark(kind: GitFileKind, theme: &Theme) -> (&'static str, Color) {
    match kind {
        GitFileKind::Added => ("A", theme.success),
        GitFileKind::Untracked => ("U", theme.success),
        GitFileKind::Modified => ("M", theme.warning),
        GitFileKind::Deleted => ("D", theme.danger),
        GitFileKind::Renamed => ("R", theme.info),
        GitFileKind::Copied => ("C", theme.info),
        GitFileKind::TypeChanged => ("T", theme.warning),
        GitFileKind::Conflicted => ("!", theme.danger),
        GitFileKind::Other => ("·", theme.muted),
    }
}
