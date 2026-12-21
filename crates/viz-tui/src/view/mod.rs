mod context;
mod diff;
mod markdown;
mod overlay;
mod plan;
mod text;
mod timeline;

use ratatui::{
    Frame,
    layout::{
        Constraint::{Length, Min},
        Layout, Margin, Rect,
    },
    style::{Style, Stylize as _},
    text::{Line, Span, Text},
    widgets::{Block, Borders, Clear},
};
use viz_app::{Drafts, FleetState, ThreadContext};

use self::text::Ink;
pub use self::text::dense_roles;
use crate::{
    App,
    app::{DockPreference, Focus, Hit},
    images::{AttachmentKey, Images},
    sidebar::Target,
};

#[derive(Debug, Default)]
pub struct Geometry {
    pub(crate) area: Rect,
    pub(crate) hits: Vec<(Rect, Hit)>,
    pub(crate) max_scroll: usize,
    pub(crate) context_rect: Rect,
    pub(crate) context_max_scroll: usize,
    pub(crate) form_safe: Option<bool>,
    pub(crate) visible_attachments: Vec<AttachmentKey>,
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

/// Which docked panels are visible at `width`.
pub const fn dock_visible(
    width: u16,
    context: DockPreference,
    sidebar_dock: DockPreference,
) -> (bool, bool) {
    if width < 110 {
        return (false, false);
    }
    let right_wanted = match context {
        DockPreference::Shown => true,
        DockPreference::Hidden => false,
        DockPreference::Auto => width >= 168,
    };
    let left_wanted = match sidebar_dock {
        DockPreference::Shown => true,
        DockPreference::Hidden => false,
        DockPreference::Auto => width >= 140 || !right_wanted,
    };
    if width < 140 {
        // Below 140, the chat lane needs at least 80 columns, so only one
        // 30-column dock can be visible; an explicitly opened Context Panel
        // hides the sidebar.
        if right_wanted {
            return (false, true);
        }
        return (left_wanted, false);
    }
    (left_wanted, right_wanted)
}

impl Panels {
    fn new(
        body: Rect,
        context: DockPreference,
        sidebar_dock: DockPreference,
        focus: Focus,
    ) -> Self {
        let width = body.width;
        if width < 110 {
            let drawer = width.min(38);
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
        let (left_on, right_on) = dock_visible(width, context, sidebar_dock);
        let dock = if width >= 168 { 36 } else { 30 };
        let left_width = if left_on { dock } else { 0 };
        let right_width = if right_on { dock } else { 0 };
        let left = Rect::new(body.x, body.y, left_width, body.height);
        let right = Rect::new(
            body.right().saturating_sub(right_width),
            body.y,
            right_width,
            body.height,
        );
        let chat = Rect::new(
            body.x + left_width,
            body.y,
            body.width.saturating_sub(left_width + right_width),
            body.height,
        );
        Self { left, right, chat }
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

fn keycap(label: &'static str, ink: &Ink) -> Span<'static> {
    Span::styled(label, Style::new().bg(ink.chip_fill).fg(ink.text_secondary))
}

/// Draws the full fleet shell and records pointer geometry.
pub fn render(frame: &mut Frame<'_>, render: Render<'_>) -> Geometry {
    let app = render.app;
    let fleet = render.fleet;
    let drafts = render.drafts;
    let images = render.images;
    let mut geometry = Geometry {
        area: frame.area(),
        ..Geometry::default()
    };
    let ink = &app.roles;
    let active_key = app.active().cloned();
    let bot_timers = active_key
        .as_ref()
        .and_then(|key| {
            let bot = crate::app::bot_handle(fleet, key)?;
            Some(app.bot_timers(&key.env, &bot))
        })
        .unwrap_or(&[]);
    let context = active_key
        .as_ref()
        .and_then(|key| ThreadContext::project(fleet, key, bot_timers));
    let [header, rule, body, status] =
        Layout::vertical([Length(1), Length(1), Min(0), Length(1)]).areas(geometry.area);
    frame.render_widget(Block::new().bg(ink.canvas).fg(ink.text), geometry.area);
    let tabs = app.tabs.views(fleet, drafts);
    let strip = app.header(frame, header, fleet, &tabs);
    app.tab_strip(frame, strip, &tabs, &mut geometry.hits);
    frame.render_widget(Block::new().borders(Borders::TOP).fg(ink.hairline), rule);
    let panels = Panels::new(body, app.context, app.sidebar_dock, app.focus);
    let lane = inset(panels.chat, 2);
    let (timeline, composer, gap) = app.chat_areas(lane);
    app.timeline(frame, timeline, fleet, app.active(), images, &mut geometry);
    app.composer_card(frame, composer, fleet, context.as_ref());
    geometry.hits.push((composer, Hit::Composer));
    frame.render_widget(Line::from(app.notice.as_str()).fg(ink.warning), gap);
    if geometry.area.width < 110 && app.focus != Focus::Composer {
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
            images,
            app.appearance,
            ink,
            app.context_scroll,
            &mut geometry.hits,
        );
        geometry.context_rect = panels.right;
    }
    app.status(frame, status, fleet);
    app.overlay(frame, &mut geometry);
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

    fn chat_areas(&self, lane: Rect) -> (Rect, Rect, Rect) {
        let composer_width = lane.width.saturating_sub(4).max(1);
        let mut measured = self.composer.clone();
        let input_rows = measured.measure(composer_width).preferred_rows.clamp(1, 6);
        let desired = input_rows.saturating_add(3);
        let max_composer = lane.height.saturating_sub(1).min(desired);
        let composer_height = desired.min(max_composer).min(lane.height);
        let timeline_height = lane
            .height
            .saturating_sub(composer_height)
            .saturating_sub(1);
        let timeline = Rect::new(lane.x, lane.y, lane.width, timeline_height);
        let composer = Rect::new(
            lane.x,
            lane.y + timeline_height,
            lane.width,
            composer_height,
        );
        let gap = Rect::new(
            lane.x,
            lane.y + timeline_height + composer_height,
            lane.width,
            lane.height
                .saturating_sub(timeline_height + composer_height)
                .min(1),
        );
        (timeline, composer, gap)
    }

    fn status(&self, frame: &mut Frame<'_>, status: Rect, fleet: &FleetState) {
        let ink = &self.roles;
        let path = self
            .active()
            .and_then(|key| fleet.summary(key))
            .map_or_else(
                || "New thread".to_owned(),
                |summary| {
                    let mut path = summary
                        .repo
                        .rsplit('/')
                        .next()
                        .unwrap_or_default()
                        .to_owned();
                    if let Some(worktree) = &summary.worktree {
                        path.push_str(" / ");
                        path.push_str(worktree.rsplit('/').next().unwrap_or_default());
                    }
                    path
                },
            );
        frame.render_widget(Block::new().bg(ink.surface), status);
        pair(
            frame,
            inset(status, 1),
            Line::from(vec![
                format!("@{}  ", self.env).fg(ink.accent_text),
                format!("{path}  │  {:?}", self.focus).fg(ink.text_secondary),
            ]),
            Line::from(if status.width < 110 {
                "^B Sidebar  ^] Context  ^Q Quit"
            } else {
                "Ctrl+B Sidebar   Ctrl+] Context   Ctrl+Q Quit"
            })
            .fg(ink.muted),
        );
    }

    fn header(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        fleet: &FleetState,
        tabs: &[viz_app::TabView],
    ) -> Rect {
        let ink = &self.roles;
        let connected = fleet.envs().iter().filter(|env| env.is_connected()).count();

        let presence = tabs
            .iter()
            .find(|tab| Some(&tab.key) == self.active())
            .map_or_else(String::new, |tab| format!("{:?}  │  ", tab.presence));
        let summary = format!("{presence}● {connected}/{} online ", fleet.envs().len());
        let [brand, strip, connection] = Layout::horizontal([
            Length(7),
            Min(0),
            Length(u16::try_from(Line::from(summary.as_str()).width()).unwrap_or_default()),
        ])
        .areas(area);
        frame.render_widget("  viz".bold().fg(ink.accent_text), brand);
        frame.render_widget(
            summary.fg(if connected == fleet.envs().len() {
                ink.success
            } else {
                ink.warning
            }),
            connection,
        );
        strip
    }

    fn tab_strip(
        &self,
        frame: &mut Frame<'_>,
        strip: Rect,
        tabs: &[viz_app::TabView],
        hits: &mut Vec<(Rect, Hit)>,
    ) {
        let ink = &self.roles;
        let active = tabs
            .iter()
            .position(|tab| Some(&tab.key) == self.active())
            .unwrap_or_default();
        let capacity = usize::from(strip.width / 26).max(1);
        let start = (active + 1).saturating_sub(capacity);
        let width =
            (strip.width / u16::try_from(tabs.len().clamp(1, capacity)).unwrap_or(1)).min(40);
        if tabs.is_empty() {
            frame.render_widget(" ＋ New thread".fg(ink.text_strong), strip);
        }
        for (index, tab) in tabs.iter().enumerate().skip(start).take(capacity) {
            let slot = Rect::new(
                strip.x + u16::try_from(index - start).unwrap_or_default() * width,
                strip.y,
                width,
                strip.height,
            );
            let mark = if tab.attention {
                "!"
            } else if tab.unread {
                "•"
            } else if tab.dirty {
                "*"
            } else {
                " "
            };
            let title = Line::from(vec![
                if index == active { "▌" } else { "│" }.fg(if index == active {
                    ink.accent
                } else {
                    ink.hairline
                }),
                format!(" @{} ", tab.key.env)
                    .bg(ink.chip_fill)
                    .fg(ink.accent_text),
                format!(" {mark} ").fg(ink.warning),
                tab.title.as_str().fg(ink.text_strong),
            ]);
            if index == active {
                frame.render_widget(Block::new().bg(ink.surface), slot);
            }
            label(
                frame,
                Rect {
                    width: width.saturating_sub(1),
                    ..slot
                },
                title,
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
        frame.render_widget(Clear, area);
        frame.render_widget(
            Block::new()
                .borders(Borders::RIGHT)
                .border_style(ink.hairline)
                .bg(ink.sidebar)
                .fg(ink.text),
            area,
        );
        let inner = inset(area, 1);
        let filter = if self.focus == Focus::Sidebar {
            format!("⌕ {}▏", self.sidebar.query)
        } else if self.sidebar.query.is_empty() {
            "⌕ Filter   Ctrl+B".into()
        } else {
            format!("⌕ {}", self.sidebar.query)
        };
        frame.render_widget(filter.fg(ink.muted), row(inner, 0));
        let rows = self.sidebar.rows(fleet, &self.steering);
        hits.push((row(inner, 0), Hit::Filter));
        let selected = self.sidebar.index.min(rows.len().saturating_sub(1));
        let start = (selected + 3).saturating_sub(usize::from(area.height));
        for (offset, (index, item)) in rows.iter().enumerate().skip(start).enumerate() {
            let slot = row(inner, u16::try_from(offset + 2).unwrap_or(u16::MAX));
            if slot.is_empty() {
                break;
            }
            let style = match &item.target {
                Target::Heading => Style::new().fg(ink.muted).bold(),
                Target::Env(_) => Style::new().fg(ink.accent_text).bold(),
                Target::Repo(..) => Style::new().fg(ink.text_strong).bold(),
                Target::Thread(key) if Some(key) == self.active() => {
                    Style::new().bg(ink.selected_subtle).fg(ink.accent_text)
                }
                Target::Thread(_) => Style::new().fg(ink.text),
            };
            let style = if item.steering {
                style.fg(ink.steer)
            } else {
                style
            };
            let style = if self.focus == Focus::Sidebar && index == selected {
                style.bg(ink.selected)
            } else {
                style
            };
            frame.render_widget(Block::new().style(style), slot);
            label(frame, slot, Line::styled(item.text.as_str(), style));
            hits.push((slot, Hit::Side(index)));
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "composer paints its input, placeholder, session meta, and keycaps together"
    )]
    fn composer_card(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        fleet: &FleetState,
        context: Option<&ThreadContext>,
    ) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let ink = &self.roles;
        let busy = self.busy(fleet);
        let steering = self.active_steering(fleet);
        let border = if busy { ink.steer } else { ink.border_control };
        let title = if steering {
            " ◆ Steering "
        } else if busy {
            " Steer "
        } else {
            " Prompt "
        };
        let block = Block::bordered()
            .border_type(ratatui::widgets::BorderType::Rounded)
            .title(title)
            .border_style(border)
            .bg(ink.surface);
        let inner = inset(block.inner(area), 1);
        let [input, meta] = Layout::vertical([Min(0), Length(1)]).areas(inner);
        frame.render_widget(block, area);
        if input.height > 0 && input.width > 0 {
            let mut styled = self.composer.clone();
            styled.set_style(Style::new().fg(ink.text).bg(ink.surface));
            styled.set_cursor_line_style(Style::new().bg(ink.surface));
            let focused = self.focus == Focus::Composer && self.dialogs.top().is_none();
            styled.set_cursor_style(if focused {
                Style::new()
                    .fg(if busy { ink.on_steer } else { ink.on_accent })
                    .bg(if busy { ink.steer } else { ink.accent })
            } else {
                Style::new().fg(ink.text).bg(ink.surface)
            });
            let placeholder = if self.active().is_none() {
                "Start a thread — type a prompt and press Enter"
            } else if busy {
                "Steer the running turn…"
            } else {
                "Type a message…"
            };
            styled.set_styled_placeholder(Text::from(Line::from(Span::styled(
                placeholder.to_owned(),
                Style::new().fg(ink.faint).bg(ink.surface),
            ))));
            frame.render_widget(&styled, input);
        }
        let mut parts = Vec::new();
        if let Some(context) = context {
            let session = &context.session;
            parts.push(
                format!(
                    "{} · {} · {}  ",
                    session.harness.as_deref().unwrap_or("default"),
                    session.settings.model.as_deref().unwrap_or("default"),
                    session.settings.thinking.as_deref().unwrap_or("auto")
                )
                .fg(ink.text_secondary),
            );
            parts.push(
                format!(" {:?} ", session.presence)
                    .fg(ink.info)
                    .bg(ink.chip_fill),
            );
        }
        let action_ink = if busy { ink.steer } else { ink.accent_text };
        pair(
            frame,
            meta,
            Line::from(parts),
            Line::from(vec![
                keycap(" Enter ", ink),
                if busy { " steer  " } else { " send  " }.fg(action_ink),
                keycap(" Ctrl+P ", ink),
                "  ".into(),
                keycap(" F1 ", ink),
            ]),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{DockPreference, Focus, Panels, Rect, dock_visible};
    #[test]
    fn docks_keep_reading_space_and_drawers_overlay() {
        for (width, context, left, right) in [
            (109, DockPreference::Auto, 0, 0),
            (110, DockPreference::Auto, 30, 0),
            (139, DockPreference::Shown, 0, 30),
            (140, DockPreference::Shown, 30, 30),
            (167, DockPreference::Auto, 30, 0),
            (168, DockPreference::Auto, 36, 36),
        ] {
            let panels = Panels::new(
                Rect::new(0, 0, width, 40),
                context,
                DockPreference::Auto,
                Focus::Composer,
            );
            assert_eq!((panels.left.width, panels.right.width), (left, right));
            assert!(panels.chat.width >= 80);
        }
        let narrow = Rect::new(0, 0, 92, 30);
        let panels = Panels::new(
            narrow,
            DockPreference::Auto,
            DockPreference::Auto,
            Focus::Sidebar,
        );
        assert_eq!(panels.chat, narrow);
        assert!(!panels.left.is_empty());
        assert_eq!(
            dock_visible(130, DockPreference::Auto, DockPreference::Hidden),
            (false, false)
        );
        assert_eq!(
            dock_visible(130, DockPreference::Shown, DockPreference::Shown),
            (false, true)
        );
    }
}
