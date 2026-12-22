mod composer;
mod context;
mod diff;
mod home;
mod markdown;
mod overlay;
mod panel;
mod plan;
mod popup;
mod text;
mod timeline;
mod workflows;

use ratatui::{
    Frame,
    layout::{Margin, Rect},
    style::{Color, Style, Stylize as _},
    text::{Line, Span},
    widgets::{Block, Clear, Paragraph, Wrap},
};
use viz_app::{Drafts, FleetState, TabView, ThreadContext, protocol::ThreadStatus};

use self::text::Ink;
pub use self::{text::dense_roles, timeline::DocumentCache, workflows::usage_visible_rows};
use crate::{
    App,
    app::{DockPreference, Focus, Hit},
    images::{AttachmentKey, Images},
    sidebar::Target,
};

/// Below this width panels are drawers over the chat instead of docks.
const DOCKED: u16 = 110;
/// Width from which the context panel shows itself beside an open thread.
const ROOMY: u16 = 120;
/// Width from which both docks fit.
const BOTH: u16 = 140;
const SIDEBAR: u16 = 32;
const CONTEXT: u16 = 42;
const DRAWER: u16 = 38;

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub(super) const fn spinner(frame: usize) -> &'static str {
    SPINNER[frame % SPINNER.len()]
}

#[derive(Debug, Default)]
pub struct Geometry {
    pub(crate) area: Rect,
    pub(crate) hits: Vec<(Rect, Hit)>,
    pub(crate) max_scroll: usize,
    pub(crate) sidebar_rect: Rect,
    pub(crate) context_rect: Rect,
    pub(crate) context_max_scroll: usize,
    pub(crate) form_safe: Option<bool>,
    pub(crate) visible_attachments: Vec<AttachmentKey>,
    pub(crate) focus_scroll: Option<usize>,
}

/// Explicit projections and image cache needed for one pure render pass.
#[derive(Debug, Clone, Copy)]
pub struct Render<'a> {
    pub(crate) app: &'a App,
    pub(crate) fleet: &'a FleetState,
    pub(crate) drafts: &'a Drafts,
    pub(crate) images: &'a Images,
}

struct Panels {
    left: Rect,
    right: Rect,
    chat: Rect,
}

/// What wants to be beside the chat.
#[derive(Debug, Clone, Copy)]
pub struct Docks {
    pub sidebar: DockPreference,
    pub context: DockPreference,
    /// Whether a thread is open, giving the context panel something to say.
    pub thread_open: bool,
}

impl Docks {
    /// Which docks fit at `width`, as `(sidebar, context)`.
    pub const fn visible(self, width: u16) -> (bool, bool) {
        if width < DOCKED {
            return (false, false);
        }
        let sidebar = matches!(self.sidebar, DockPreference::Shown);
        let context = match self.context {
            DockPreference::Shown => true,
            DockPreference::Hidden => false,
            DockPreference::Auto => {
                self.thread_open && width >= ROOMY && (width >= BOTH || !sidebar)
            }
        };
        (sidebar && (width >= BOTH || !context), context)
    }
}

impl Panels {
    fn new(body: Rect, docks: Docks, focus: Focus) -> Self {
        let width = body.width;
        if width < DOCKED {
            let drawer = width.min(DRAWER);
            return Self {
                left: Rect {
                    width: if focus == Focus::Sidebar { drawer } else { 0 },
                    ..body
                },
                right: Rect {
                    x: body.right() - drawer,
                    width: if focus == Focus::Context { drawer } else { 0 },
                    ..body
                },
                chat: body,
            };
        }
        let (sidebar, context) = docks.visible(width);
        let left_width = if sidebar { SIDEBAR } else { 0 };
        let right_width = if context { CONTEXT } else { 0 };
        Self {
            left: Rect {
                width: left_width,
                ..body
            },
            right: Rect {
                x: body.right() - right_width,
                width: right_width,
                ..body
            },
            chat: Rect {
                x: body.x + left_width,
                width: width - left_width - right_width,
                ..body
            },
        }
    }
}

pub const fn inset(area: Rect, width: u16) -> Rect {
    area.inner(Margin::new(width, 0))
}

pub fn row(area: Rect, index: u16) -> Rect {
    let top = area.y.saturating_add(index);
    Rect::new(area.x, top, area.width, u16::from(top < area.bottom()))
}

/// Reserve a cell for an ellipsis when a single-line label runs out of space.
pub fn label(frame: &mut Frame<'_>, area: Rect, text: Line<'_>) {
    if area.width > 0 && text.width() > usize::from(area.width) {
        let width = area.width - 1;
        let ellipsis = Line::styled("…", text.style);
        frame.render_widget(text, Rect { width, ..area });
        frame.render_widget(ellipsis, Rect::new(area.x + width, area.y, 1, area.height));
    } else {
        frame.render_widget(text, area);
    }
}

pub fn pair(frame: &mut Frame<'_>, area: Rect, left: Line<'_>, right: Line<'_>) {
    let width = u16::try_from(right.width()).unwrap_or(u16::MAX);
    if width >= area.width {
        label(frame, area, left);
        return;
    }
    label(
        frame,
        Rect {
            width: area.width - width - 1,
            ..area
        },
        left,
    );
    frame.render_widget(right.right_aligned(), area);
}

/// Draws the whole screen and records pointer geometry.
pub fn render(frame: &mut Frame<'_>, render: Render<'_>) -> Geometry {
    let Render {
        app,
        fleet,
        drafts,
        images,
    } = render;
    let ink = &app.roles;
    let mut geometry = Geometry {
        area: frame.area(),
        ..Geometry::default()
    };
    frame.render_widget(Block::new().bg(ink.canvas).fg(ink.text), geometry.area);
    let context = app.active().and_then(|key| {
        let timers = crate::app::bot_handle(fleet, key)
            .map_or(&[][..], |bot| app.bot_timers(&key.env, &bot));
        ThreadContext::project(fleet, key, timers)
    });
    let tabs = app.tabs.views(fleet, drafts);
    let strip_height = u16::from(app.shows_tabs()).min(geometry.area.height);
    let strip = Rect {
        height: strip_height,
        ..geometry.area
    };
    let body = Rect {
        y: geometry.area.y + strip_height,
        height: geometry.area.height - strip_height,
        ..geometry.area
    };
    if !strip.is_empty() {
        app.tab_strip(frame, strip, &tabs, &mut geometry.hits);
    }
    let panels = Panels::new(body, app.docks(), app.focus);
    geometry.sidebar_rect = panels.left;
    let composer = app.chat(
        frame,
        panels.chat,
        Render {
            app,
            fleet,
            drafts,
            images,
        },
        context.as_ref(),
        &mut geometry,
    );
    if geometry.area.width < DOCKED && app.focus != Focus::Composer {
        app.dim(frame);
        geometry.hits.clear();
    }
    if !panels.left.is_empty() {
        app.tree(frame, panels.left, fleet, &mut geometry.hits);
    }
    if !panels.right.is_empty() {
        geometry.context_max_scroll = context::render_panel(
            frame,
            panels.right,
            context.as_ref(),
            fleet,
            ink,
            app.context_scroll,
            &mut geometry.hits,
        );
        geometry.context_rect = panels.right;
    }
    if app.focus == Focus::Composer && app.dialogs.top().is_none() {
        app.which_key(frame, composer, &mut geometry.hits);
        if let Some(popup) = app.popup.as_ref() {
            popup::render_popup(frame, popup, composer, ink);
        }
    }
    app.overlay(frame, fleet, &mut geometry);
    app.toast(frame);
    geometry
}

impl App {
    /// Draws the current projection with a headless image cache and no timers.
    pub fn view(&self, frame: &mut Frame<'_>, fleet: &FleetState, drafts: &Drafts) -> Geometry {
        self.view_with(frame, fleet, drafts, &Images::headless())
    }

    /// Draws the current projection with an explicit image cache.
    pub fn view_with(
        &self,
        frame: &mut Frame<'_>,
        fleet: &FleetState,
        drafts: &Drafts,
        images: &Images,
    ) -> Geometry {
        render(
            frame,
            Render {
                app: self,
                fleet,
                drafts,
                images,
            },
        )
    }

    pub(crate) const fn docks(&self) -> Docks {
        Docks {
            sidebar: self.sidebar_dock,
            context: self.context,
            thread_open: self.active().is_some(),
        }
    }

    /// Tabs are only worth a row when there is somewhere else to go.
    fn shows_tabs(&self) -> bool {
        self.tabs.len() > usize::from(self.active().is_some())
    }

    /// Paints the transcript or home screen with the prompt under it, and
    /// returns where the prompt went.
    fn chat(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        render: Render<'_>,
        context: Option<&ThreadContext>,
        geometry: &mut Geometry,
    ) -> Rect {
        let lane = inset(area, 2);
        let Some(key) = self.active() else {
            return self.home(frame, lane, render, geometry);
        };
        let height = self
            .composer_height(lane.width, render)
            .min(lane.height.saturating_sub(1));
        let composer = Rect {
            y: lane.bottom().saturating_sub(height + 1),
            height,
            ..lane
        };
        let timeline = Rect {
            height: composer.y.saturating_sub(lane.y + 1),
            ..lane
        };
        self.timeline(
            frame,
            timeline,
            render.fleet,
            Some(key),
            render.images,
            geometry,
        );
        self.composer_card(frame, composer, render, &mut geometry.hits);
        let footer = Rect {
            y: composer.bottom(),
            height: 1.min(lane.height),
            ..lane
        };
        self.footer(frame, footer, render.fleet, context, &mut geometry.hits);
        composer
    }

    /// A message in the top right corner until the next key press.
    fn toast(&self, frame: &mut Frame<'_>) {
        if self.notice.is_empty() {
            return;
        }
        let ink = &self.roles;
        let viewport = frame.area();
        let room = viewport.width.saturating_sub(4).min(56);
        if room < 8 || viewport.height < 4 {
            return;
        }
        let text = Paragraph::new(self.notice.as_str()).wrap(Wrap { trim: true });
        let wanted = u16::try_from(Line::from(self.notice.as_str()).width()).unwrap_or(u16::MAX);
        let width = wanted.saturating_add(4).min(room);
        let lines = u16::try_from(text.line_count(width - 4)).unwrap_or(u16::MAX);
        let height = lines.saturating_add(2).min(viewport.height - 2).min(6);
        let area = Rect::new(viewport.right() - width - 2, viewport.y + 1, width, height);
        frame.render_widget(Clear, area);
        frame.render_widget(Block::new().bg(ink.surface_raised).fg(ink.text), area);
        for offset in 0..height {
            let edge = Rect::new(area.x, area.y + offset, 1, 1);
            frame.render_widget("┃".fg(ink.warning), edge);
        }
        frame.render_widget(text, area.inner(Margin::new(2, 1)));
    }

    /// Lists what the leader key can do next.
    fn which_key(&self, frame: &mut Frame<'_>, composer: Rect, hits: &mut Vec<(Rect, Hit)>) {
        use crate::{
            app::Armed,
            keymap::{BINDINGS, Chord, Command},
        };
        const COLUMN: u16 = 28;
        if self.armed != Armed::Leader || composer.width < COLUMN {
            return;
        }
        let ink = &self.roles;
        let entries = BINDINGS
            .iter()
            .filter(|binding| {
                matches!(binding.chord, Chord::Leader(_))
                    && !matches!(binding.command, Command::Tab(_))
            })
            .collect::<Vec<_>>();
        let inner_width = composer.width - 4;
        let columns = usize::from((inner_width / COLUMN).max(1));
        let rows = entries.len().div_ceil(columns);
        let height = u16::try_from(rows + 2).unwrap_or(u16::MAX).min(composer.y);
        if height < 3 {
            return;
        }
        let area = Rect::new(composer.x, composer.y - height, composer.width, height);
        frame.render_widget(Clear, area);
        frame.render_widget(Block::new().bg(ink.surface_raised).fg(ink.text), area);
        let inner = area.inner(Margin::new(2, 1));
        for (index, binding) in entries.into_iter().enumerate() {
            let line = row(inner, u16::try_from(index % rows).unwrap_or(u16::MAX));
            let column = u16::try_from(index / rows).unwrap_or(u16::MAX);
            let slot = Rect {
                x: line.x + column * COLUMN,
                width: COLUMN - 1,
                ..line
            };
            let typed = binding.hint.rsplit(' ').next().unwrap_or_default();
            label(
                frame,
                slot,
                Line::from(vec![
                    format!("{typed:<5}").fg(ink.accent_text),
                    binding.command.title().fg(ink.text_secondary),
                ]),
            );
            hits.push((slot, Hit::Run(binding.command)));
        }
    }

    fn status_dot(&self, status: ThreadStatus, unread: bool) -> Span<'static> {
        let ink = &self.roles;
        match status {
            ThreadStatus::Working => "●".fg(ink.accent),
            ThreadStatus::Steering => "●".fg(ink.steer),
            ThreadStatus::WaitingQuestion => "●".fg(ink.warning),
            ThreadStatus::Error => "●".fg(ink.danger),
            ThreadStatus::Idle if unread => "●".fg(ink.success),
            ThreadStatus::Idle => "·".fg(ink.faint),
        }
    }

    fn tab_strip(
        &self,
        frame: &mut Frame<'_>,
        strip: Rect,
        tabs: &[TabView],
        hits: &mut Vec<(Rect, Hit)>,
    ) {
        let ink = &self.roles;
        frame.render_widget(Block::new().bg(ink.sidebar), strip);
        let active = tabs
            .iter()
            .position(|tab| Some(&tab.key) == self.active())
            .unwrap_or_default();
        let capacity = usize::from(strip.width / 24).max(1);
        let start = (active + 1).saturating_sub(capacity);
        let width =
            (strip.width / u16::try_from(tabs.len().clamp(1, capacity)).unwrap_or(1)).min(32);
        for (index, tab) in tabs.iter().enumerate().skip(start).take(capacity) {
            let slot = Rect {
                x: strip.x + u16::try_from(index - start).unwrap_or_default() * width,
                width,
                ..strip
            };
            let current = Some(&tab.key) == self.active();
            let mut title = vec![
                " ".into(),
                self.status_dot(tab.status, tab.unread),
                " ".into(),
                tab.title
                    .clone()
                    .fg(if current { ink.text_strong } else { ink.muted }),
            ];
            if tab.dirty {
                title.push("*".fg(ink.muted));
            }
            if let Some(env) = &tab.env_badge {
                title.push(format!(" {env}").fg(ink.faint));
            }
            if current {
                frame.render_widget(Block::new().bg(ink.surface_raised), slot);
            }
            label(
                frame,
                Rect {
                    width: width.saturating_sub(1),
                    ..slot
                },
                Line::from(title),
            );
            hits.push((slot, Hit::Open(tab.key.clone())));
        }
    }

    fn tree(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        fleet: &FleetState,
        hits: &mut Vec<(Rect, Hit)>,
    ) {
        let ink = &self.roles;
        let focused = self.focus == Focus::Sidebar;
        frame.render_widget(Clear, area);
        frame.render_widget(Block::new().bg(ink.sidebar).fg(ink.text), area);
        let inner = area.inner(Margin::new(2, 1));
        let query = self.sidebar.query.as_str();
        let filter = if focused {
            panel::field(query, "", "Filter", ink)
        } else if query.is_empty() {
            Line::from("Filter").fg(ink.faint)
        } else {
            Line::from(query).fg(ink.text)
        };
        frame.render_widget(filter, row(inner, 0));
        hits.push((row(inner, 0), Hit::Filter));
        let rows = self.sidebar.rows(fleet, &self.steering);
        let selected = self.sidebar.index.min(rows.len().saturating_sub(1));
        let start = (selected + 3).saturating_sub(usize::from(inner.height));
        for (offset, (index, item)) in rows.iter().enumerate().skip(start).enumerate() {
            let slot = row(inner, u16::try_from(offset + 2).unwrap_or(u16::MAX));
            if slot.is_empty() {
                break;
            }
            let style = match &item.target {
                Target::Heading => Style::new().fg(ink.faint),
                Target::Env(_) => Style::new().fg(ink.accent_text).bold(),
                Target::Repo(..) => Style::new().fg(ink.text_strong).bold(),
                Target::Thread(key) if Some(key) == self.active() => {
                    Style::new().fg(ink.accent_text)
                }
                Target::Thread(_) => Style::new().fg(ink.text_secondary),
            };
            let style = if focused && index == selected {
                Style::new().bg(ink.accent).fg(ink.on_accent)
            } else if item.steering {
                style.fg(ink.steer)
            } else {
                style
            };
            frame.render_widget(Block::new().style(style), slot);
            label(frame, slot, Line::styled(item.text.as_str(), style));
            hits.push((slot, Hit::Side(index)));
        }
    }

    /// Pushes everything already painted back behind a modal.
    fn dim(&self, frame: &mut Frame<'_>) {
        let canvas = self.roles.canvas;
        for cell in &mut frame.buffer_mut().content {
            cell.fg = fade(cell.fg, canvas);
            cell.bg = fade(cell.bg, canvas);
        }
    }
}

/// Mixes `color` most of the way into `canvas`.
fn fade(color: Color, canvas: Color) -> Color {
    let (Color::Rgb(red, green, blue), Color::Rgb(to_red, to_green, to_blue)) = (color, canvas)
    else {
        return color;
    };
    let mix = |from: u8, to: u8| {
        let blended = (u16::from(from) * 2 + u16::from(to) * 3) / 5;
        u8::try_from(blended).unwrap_or(u8::MAX)
    };
    Color::Rgb(mix(red, to_red), mix(green, to_green), mix(blue, to_blue))
}

#[cfg(test)]
mod tests {
    use super::{DockPreference, Docks, Focus, Panels, Rect};

    fn docks(sidebar: DockPreference, context: DockPreference) -> Docks {
        Docks {
            sidebar,
            context,
            thread_open: true,
        }
    }

    #[test]
    fn docks_keep_reading_space() {
        use DockPreference::{Auto, Hidden, Shown};
        for (width, sidebar, context, left, right) in [
            (109, Shown, Shown, 0, 0),
            (110, Auto, Auto, 0, 0),
            (110, Shown, Auto, 32, 0),
            (120, Auto, Auto, 0, 42),
            (120, Auto, Hidden, 0, 0),
            (139, Shown, Auto, 32, 0),
            (139, Shown, Shown, 0, 42),
            (140, Shown, Auto, 32, 42),
        ] {
            let body = Rect::new(0, 0, width, 40);
            let panels = Panels::new(body, docks(sidebar, context), Focus::Composer);
            assert_eq!(
                (panels.left.width, panels.right.width),
                (left, right),
                "at {width}"
            );
            assert!(panels.chat.width >= 66);
        }
    }

    #[test]
    fn context_stays_away_until_a_thread_is_open() {
        let home = Docks {
            thread_open: false,
            ..docks(DockPreference::Auto, DockPreference::Auto)
        };
        assert_eq!(home.visible(200), (false, false));
    }

    #[test]
    fn narrow_drawers_cover_the_chat_instead_of_shrinking_it() {
        let narrow = Rect::new(0, 0, 92, 30);
        let auto = docks(DockPreference::Auto, DockPreference::Auto);
        let panels = Panels::new(narrow, auto, Focus::Sidebar);
        assert_eq!(panels.chat, narrow);
        assert!(!panels.left.is_empty());
    }
}
