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
        _ => &ui::ZAP,
    }
}

fn on_key(s: &mut Desktop, ev: &KeyEvent, tx: &mut Tx, choices: &[PaletteChoice]) -> bool {
    let preedit = s.widgets.palette_query.preedit().is_some();
    let Some(key) = ui::nav_key(ev, preedit, tx).filter(|key| *key != NavKey::Escape) else {
        return false;
    };
    if choices.is_empty() {
        return true;
    }
    s.palette_key(key, choices, tx);
    true
}

fn snippet(hit: &viz_client::protocol::SearchHit, t: &Theme) -> El {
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
            .then(|| Span::new(start, end).bold().color(t.accent_text))
        })
        .collect();
    rich(hit.snippet.clone(), spans)
        .font(t.small)
        .color(t.muted)
        .truncate()
}

fn result_row(result: PaletteRow<'_>, active: bool, s: &Desktop, t: &Theme) -> El {
    let m = &s.model;
    let choice = result.choice();
    let (glyph, title) = match result {
        PaletteRow::Command(command) => (
            command_glyph(command),
            command.title(m.selection.selected().and_then(|id| m.summary(id))),
        ),
        PaletteRow::Project(_, project) => (&ui::FOLDER, project.name.as_str()),
        PaletteRow::Thread(thread) => (ui::harness_icon(&thread.harness), thread_title(thread)),
        PaletteRow::Message(hit) => (&ui::SEARCH, m.title(hit.thread)),
    };
    let mark = match result {
        PaletteRow::Project(_, project) => ui::project_mark(Some(project), ICON, t),
        _ => icon(glyph, ICON)
            .color(if active { t.accent_text } else { t.muted })
            .group_color(if active { t.accent_text } else { t.text }),
    };
    let mut item = ui::list_row(choice.key(), title)
        .leading(mark)
        .highlighted(active)
        .focus_ring_for(FIELD)
        .on_press_tx(move |s: &mut Desktop, tx| {
            s.palette_choose(choice, tx);
        });
    if let PaletteRow::Message(hit) = result {
        item = item.subtitle_el(snippet(hit, t));
    }
    if let PaletteRow::Thread(thread) = result
        && let Some(project) = thread
            .project
            .as_deref()
            .and_then(|id| m.cache().project(id))
    {
        item = item.detail(&project.name);
    }
    if let PaletteRow::Command(command) = result
        && let Some(shortcut) = shortcut(command)
    {
        item = item.trailing(ui::keybind(shortcut, t));
    }
    item.build(t)
}

fn search_note(s: &Desktop, any_choices: bool, t: &Theme) -> Option<El> {
    let m = &s.model;
    let (label, detail) = if !m.connected() {
        ("Connect to search threads and messages", None)
    } else if m.palette.filter.is_empty() || m.palette.filter.starts_with('>') {
        return None;
    } else {
        match &m.palette.search {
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
        .font(t.small)
        .color(t.faint)
        .px(S8)
        .py(S8);
    Some(if let Some(detail) = detail {
        hint.help(detail)
    } else {
        hint
    })
}

fn footer(t: &Theme) -> El {
    ui::hint_bar(
        [
            (&["↑", "↓"][..], "Navigate"),
            (&["↵"][..], "Open"),
            (&["Esc"][..], "Close"),
        ],
        None,
        false,
        t,
    )
}

/// Mounts the searchable field and its result list in the shell overlay layer.
pub fn mount(s: &Desktop, t: &Theme, layer: &mut Vec<El>) {
    let m = &s.model;
    if !m.palette.open {
        return;
    }
    if let Some(page) = m.palette.pages.stack.last() {
        page::mount(s, page, t, layer);
        return;
    }
    let recent = m.palette.filter.is_empty();
    let results = palette_rows(m, recent);
    let active = m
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
            list = list.child(ui::list_header(name, name, t));
        }
        let choice = result.choice();
        choices.push(choice);
        list = list.child(result_row(result, active == Some(choice), s, t));
    }
    if let Some(note) = search_note(s, !choices.is_empty(), t) {
        list = list.child(note.key("search-status"));
    }
    let field = query_input(s, "Search commands, projects, threads, and messages")
        .plain()
        .leading_icon(&ui::SEARCH)
        .width(None)
        .height(Size::Large.height())
        .active_descendant(active.map(PaletteChoice::key))
        .on_key(move |s, ev, tx| on_key(s, ev, tx, &choices))
        .build(&t.overlay)
        .key(FIELD);
    sheet(
        |s: &mut Desktop| s.palette_close(None),
        [
            row().w_full().px(S8).child(field),
            ui::rule(t),
            list,
            ui::rule(t),
            footer(t),
        ],
        t,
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

fn query_input(s: &Desktop, label: &str) -> TextInput {
    rune_kit::TextInput::new(&s.widgets.palette_query)
        .label(label)
        .placeholder(label)
        .width(None)
        .large()
        .on_edit(|s: &mut Desktop| &mut s.widgets.palette_query)
        .on_change(|s: &mut Desktop, tx| {
            let text = s.widgets.palette_query.text.clone();
            s.palette_query_changed(text, tx.clock(), tx);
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
        _ => None,
    }
}
