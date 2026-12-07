//! View and direct actions for the keyboard command palette.

mod actions;
mod page;

use rune::{El, Icon, KeyEvent, ScrollSpec, Span, Tx, col, el, icon, rich, row, text};
use rune_kit::TextInput;
use viz_client::commands::CommandId;

use crate::{
    app::Desktop,
    keymap::Bind,
    motion,
    state::{PaletteChoice, PaletteRow, PaletteSearch, palette_rows, thread_title},
    theme::{DIALOG_INSET, ICON, PALETTE_WIDTH, RADIUS_SURFACE, S8, S16, S32, Size, Theme},
    ui::{self, NavKey},
};

const FIELD: &str = "palette-query";
const LIST: &str = "palette-results";
/// The result list's height: eight one-line rows.
const LIST_HEIGHT: f32 = S32 * 8.0;

const fn command_glyph(command: CommandId) -> &'static Icon {
    match command {
        CommandId::Projects => &ui::FOLDER,
        CommandId::ProjectSettings | CommandId::HarnessSettings => &ui::SETTINGS,
        CommandId::Import | CommandId::Archive => &ui::ARCHIVE,
        CommandId::AddProject => &ui::FOLDER_PLUS,
        CommandId::Env => &ui::GLOBE,
        CommandId::NewScratch => &ui::MESSAGE_SQUARE_DASHED,
        CommandId::New => &ui::COMPOSE,
        CommandId::Model | CommandId::Thinking => &ui::CPU,
        CommandId::Sidebar => &ui::SIDEBAR,
        CommandId::Inspector => &ui::PANEL_RIGHT,
        CommandId::Settle => &ui::CIRCLE_CHECK,
        CommandId::Read => &ui::MAIL,
        CommandId::Delete => &ui::TRASH,
        CommandId::Stop | CommandId::Cancel => &ui::STOP,
        CommandId::Resume
        | CommandId::Search
        | CommandId::Worktree
        | CommandId::Branch
        | CommandId::Attach
        | CommandId::Detach
        | CommandId::Queue
        | CommandId::Name
        | CommandId::Session
        | CommandId::Diff
        | CommandId::Agents
        | CommandId::Parent
        | CommandId::Continue
        | CommandId::Copy
        | CommandId::Hotkeys
        | CommandId::Quit => &ui::ZAP,
    }
}

fn on_key(desktop: &mut Desktop, ev: &KeyEvent, tx: &mut Tx, choices: &[PaletteChoice]) -> bool {
    let preedit = desktop.widgets.palette_query.preedit().is_some();
    let Some(key) = ui::nav_key(ev, preedit, tx).filter(|key| *key != NavKey::Escape) else {
        return false;
    };
    if choices.is_empty() {
        return true;
    }
    desktop.palette_key(key, choices, tx);
    true
}

fn snippet(hit: &viz_client::protocol::SearchHit, theme: &Theme) -> El {
    let spans = hit
        .highlights
        .iter()
        .filter_map(|span| {
            let start = usize::try_from(span.start).ok()?;
            let end = usize::try_from(span.end).ok()?;
            (start < end
                && end <= hit.snippet.len()
                && hit.snippet.is_char_boundary(start)
                && hit.snippet.is_char_boundary(end))
            .then(|| Span::new(start, end).bold().color(theme.accent_text))
        })
        .collect();
    rich(hit.snippet.clone(), spans)
        .font(theme.small)
        .color(theme.muted)
        .truncate()
}

fn result_row(result: PaletteRow<'_>, active: bool, desktop: &Desktop, theme: &Theme) -> El {
    let model = &desktop.model;
    let choice = result.choice();
    let (glyph, title) = match result {
        PaletteRow::Command(command) => (
            command_glyph(command),
            command.title(model.selection.selected().and_then(|id| model.summary(id))),
        ),
        PaletteRow::Project(_, project) => (&ui::FOLDER, project.name.as_str()),
        PaletteRow::Thread(thread) => (ui::harness_icon(&thread.harness), thread_title(thread)),
        PaletteRow::Message(hit) => (&ui::SEARCH, model.title(hit.thread)),
    };
    let mark = match result {
        PaletteRow::Project(_, project) => ui::project_mark(Some(project), ICON, theme),
        PaletteRow::Command(_) | PaletteRow::Thread(_) | PaletteRow::Message(_) => {
            icon(glyph, ICON)
                .color(if active {
                    theme.accent_text
                } else {
                    theme.muted
                })
                .group_color(if active {
                    theme.accent_text
                } else {
                    theme.text
                })
        }
    };
    let mut item = ui::list_row(choice.key(), title)
        .leading(mark)
        .highlighted(active)
        .focus_ring_for(FIELD)
        .on_press_tx(move |desktop: &mut Desktop, tx| {
            desktop.palette_choose(choice, tx);
        });
    if let PaletteRow::Message(hit) = result {
        item = item.subtitle_el(snippet(hit, theme));
    }
    if let PaletteRow::Thread(thread) = result
        && let Some(project) = thread
            .project
            .as_deref()
            .and_then(|id| model.cache.project(id))
    {
        item = item.detail(&project.name);
    }
    if let PaletteRow::Command(command) = result
        && let Some(shortcut) = shortcut(command)
    {
        item = item.trailing(ui::keybind(shortcut, theme));
    }
    item.build(theme)
}

fn search_note(desktop: &Desktop, any_choices: bool, theme: &Theme) -> Option<El> {
    let model = &desktop.model;
    let (label, detail) = if !model.connected() {
        ("Connect to search threads and messages", None)
    } else if model.palette.filter.is_empty() || model.palette.filter.starts_with('>') {
        return None;
    } else {
        match &model.palette.search {
            PaletteSearch::Idle | PaletteSearch::Debouncing(_) | PaletteSearch::Pending(_) => {
                ("Searching messages…", None)
            }
            PaletteSearch::Complete(Ok(hits)) if hits.is_empty() && !any_choices => {
                ("No results", None)
            }
            PaletteSearch::Complete(Err(error)) => ("Message search failed", Some(error)),
            PaletteSearch::Complete(Ok(_)) => return None,
        }
    };
    let hint = text(label)
        .role("status")
        .font(theme.small)
        .color(theme.faint)
        .px(S8)
        .py(S8);
    Some(if let Some(detail) = detail {
        hint.help(detail)
    } else {
        hint
    })
}

fn footer(theme: &Theme) -> El {
    ui::hint_bar(
        [
            (&["↑", "↓"][..], "Navigate"),
            (&["↵"][..], "Open"),
            (&["Esc"][..], "Close"),
        ],
        None,
        false,
        theme,
    )
}

/// Mounts the searchable field and its result list in the shell overlay layer.
#[expect(
    clippy::too_many_lines,
    reason = "the palette overlay composes its query, results, and footer as one surface"
)]
pub fn mount(desktop: &Desktop, theme: &Theme, layer: &mut Vec<El>) {
    let model = &desktop.model;
    if !model.palette.open {
        return;
    }
    if let Some(page) = model.palette.pages.stack.last() {
        page::mount(desktop, page, theme, layer);
        return;
    }
    let recent = model.palette.filter.is_empty();
    let results = palette_rows(model, recent);
    let active = model
        .palette
        .active
        .filter(|choice| results.iter().any(|result| result.choice() == *choice))
        .or_else(|| results.first().map(|result| result.choice()));
    let mut list = col()
        .key(LIST)
        .role("listbox")
        .label("Palette results")
        .w_full()
        .max_h(LIST_HEIGHT)
        .min_h(0.0)
        .padding(S8)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .scroll_edge_fade(S16)
        .instant_changes();
    let mut choices = Vec::with_capacity(results.len());
    let mut group = "";
    for result in results {
        let name = result.group(recent);
        if name != group {
            group = name;
            list = list.child(ui::list_header(name, name, theme));
        }
        let choice = result.choice();
        choices.push(choice);
        list = list.child(result_row(result, active == Some(choice), desktop, theme));
    }
    if let Some(note) = search_note(desktop, !choices.is_empty(), theme) {
        list = list.child(note.key("search-status"));
    }
    let field = query_input(desktop, "Search commands, projects, threads, and messages")
        .plain()
        .leading_icon(&ui::SEARCH)
        .width(None)
        .height(Size::Large.height())
        .active_descendant(active.map(PaletteChoice::key))
        .on_key(move |desktop, ev, tx| on_key(desktop, ev, tx, &choices))
        .build(&theme.overlay)
        .key(FIELD);
    sheet(
        |desktop: &mut Desktop| desktop.palette_close(None),
        [
            row().w_full().px(S8).child(field),
            ui::rule(theme),
            list,
            ui::rule(theme),
            footer(theme),
        ],
        theme,
        layer,
    );
}

/// Mounts the frameless command-palette sheet over `layer`.
fn sheet<S: 'static>(
    close: impl Fn(&mut S) + 'static,
    body: impl IntoIterator<Item = El>,
    theme: &Theme,
    layer: &mut Vec<El>,
) {
    let panel = ui::overlay_surface(
        col()
            .label("Command palette")
            .children(body)
            .key("palette-dialog")
            .role("dialog")
            .w_full()
            .max_w(PALETTE_WIDTH),
        RADIUS_SURFACE,
        theme,
    )
    .clip_rounded(RADIUS_SURFACE)
    .transition(motion::dialog())
    .modal(true, close);
    layer.push(
        rune_kit::scrim("palette-scrim", |_: &mut S| {})
            .fill(theme.scrim)
            .transition(motion::scrim())
            .a11y_hidden(),
    );
    layer.push(
        el().key("palette-layer")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .padding(DIALOG_INSET)
            .center()
            .child(panel),
    );
}

fn query_input(desktop: &Desktop, label: &str) -> TextInput {
    TextInput::new(&desktop.widgets.palette_query)
        .label(label)
        .placeholder(label)
        .width(None)
        .large()
        .on_edit(|desktop: &mut Desktop| &mut desktop.widgets.palette_query)
        .on_change(|desktop: &mut Desktop, tx| {
            let text = desktop.widgets.palette_query.text.clone();
            desktop.palette_query_changed(text, tx.clock(), tx);
        })
}

/// The chord bound to a palette command, when there is one.
const fn shortcut(command: CommandId) -> Option<Bind> {
    match command {
        CommandId::New => Some(Bind::NewThread),
        CommandId::Sidebar => Some(Bind::Sidebar),
        CommandId::Inspector => Some(Bind::Inspector),
        CommandId::Stop => Some(Bind::Stop),
        CommandId::NewScratch => Some(Bind::NewThreadWithoutProject),
        CommandId::Model => Some(Bind::ModelPicker),
        CommandId::Projects
        | CommandId::ProjectSettings
        | CommandId::AddProject
        | CommandId::Import
        | CommandId::Env
        | CommandId::Resume
        | CommandId::Search
        | CommandId::Thinking
        | CommandId::HarnessSettings
        | CommandId::Worktree
        | CommandId::Branch
        | CommandId::Attach
        | CommandId::Detach
        | CommandId::Queue
        | CommandId::Name
        | CommandId::Session
        | CommandId::Diff
        | CommandId::Agents
        | CommandId::Parent
        | CommandId::Cancel
        | CommandId::Continue
        | CommandId::Copy
        | CommandId::Hotkeys
        | CommandId::Quit
        | CommandId::Settle
        | CommandId::Read
        | CommandId::Archive
        | CommandId::Delete => None,
    }
}
