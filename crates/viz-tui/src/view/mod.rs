mod overlay;
mod timeline;
use ratatui::{
    Frame,
    layout::{
        Constraint::{Length, Min},
        Layout, Margin, Rect,
    },
    style::{Color, Style, Stylize as _},
    text::{Line, Span, Text},
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
};
use viz_app::{
    Drafts, FleetState, ThreadContext,
    protocol::{PlanEntry, PlanStatus},
};

use crate::{
    App,
    app::{Focus, Hit},
    sidebar::Target,
};
type Ink = viz_app::theme::Roles<Color>;

#[derive(Debug, Default)]
pub struct Geometry {
    pub(crate) area: Rect,
    pub(crate) hits: Vec<(Rect, Hit)>,
    pub(crate) max_scroll: usize,
    pub(crate) form_safe: Option<bool>,
}

struct Panels {
    left: Rect,
    right: Rect,
    chat: Rect,
}

/// Which docked panels are visible at `width`.
pub const fn dock_visible(
    width: u16,
    context: Option<bool>,
    sidebar_dock: Option<bool>,
) -> (bool, bool) {
    if width < 110 {
        return (false, false);
    }
    let right_wanted = match context {
        Some(value) => value,
        None => width >= 168,
    };
    let left = match sidebar_dock {
        Some(value) => value,
        None => width >= 140 || !right_wanted,
    };
    let right = right_wanted && (width >= 140 || !left);
    (left, right)
}

impl Panels {
    fn new(body: Rect, context: Option<bool>, sidebar_dock: Option<bool>, focus: Focus) -> Self {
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

const fn inset(area: Rect, width: u16) -> Rect {
    area.inner(Margin::new(width, 0))
}

fn row(area: Rect, index: u16) -> Rect {
    let top = area.y.saturating_add(index);
    Rect::new(area.x, top, area.width, u16::from(top < area.bottom()))
}

/// Reserve a cell for an ellipsis when a single-line label runs out of space.
fn label(frame: &mut Frame, area: Rect, text: Line<'_>) {
    if area.width > 0 && text.width() > usize::from(area.width) {
        let width = area.width - 1;
        let ellipsis = Line::styled("…", text.style);
        frame.render_widget(text, Rect { width, ..area });
        frame.render_widget(ellipsis, Rect::new(area.x + width, area.y, 1, area.height));
    } else {
        frame.render_widget(text, area);
    }
}

fn pair(frame: &mut Frame, area: Rect, left: Line<'_>, right: Line<'_>) {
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

fn plan(entry: &PlanEntry, ink: &Ink) -> Line<'static> {
    let (mark, color) = match entry.status {
        PlanStatus::Completed => ("✓", ink.success),
        PlanStatus::InProgress => ("●", ink.accent),
        PlanStatus::Pending => ("○", ink.muted),
    };
    Line::from(vec![
        Span::styled(format!(" {mark}  "), color),
        Span::raw(entry.content.clone()),
    ])
}

fn keycap(label: &'static str, ink: &Ink) -> Span<'static> {
    Span::styled(label, Style::new().bg(ink.chip_fill).fg(ink.text_secondary))
}

impl App {
    /// Draw the current projection and record geometry for pointer input.
    pub fn view(&self, frame: &mut Frame, fleet: &FleetState, drafts: &Drafts) -> Geometry {
        let mut geometry = Geometry {
            area: frame.area(),
            ..Geometry::default()
        };
        let ink = &self.roles;
        let context = self
            .active()
            .and_then(|key| ThreadContext::project(fleet, key, &[]));
        let [header, rule, body, status] =
            Layout::vertical([Length(1), Length(1), Min(0), Length(1)]).areas(geometry.area);
        frame.render_widget(Block::new().bg(ink.canvas).fg(ink.text), geometry.area);
        let tabs = self.tabs.views(fleet, drafts);
        let strip = self.header(frame, header, fleet, &tabs);
        self.tab_strip(frame, strip, &tabs, &mut geometry.hits);
        frame.render_widget(Block::new().borders(Borders::TOP).fg(ink.hairline), rule);
        let panels = Panels::new(body, self.context, self.sidebar_dock, self.focus);
        let lane = inset(panels.chat, 2);
        let (timeline, composer, gap) = self.chat_areas(lane);
        self.timeline(frame, timeline, fleet, &mut geometry);
        self.composer_card(frame, composer, fleet, context.as_ref());
        geometry.hits.push((composer, Hit::Composer));
        frame.render_widget(Line::from(self.notice.as_str()).fg(ink.warning), gap);
        if geometry.area.width < 110 && self.focus != Focus::Composer {
            self.dim(frame);
            geometry.hits.clear();
        }
        if !panels.left.is_empty() {
            self.tree(frame, panels.left, fleet, &mut geometry.hits);
        }
        if !panels.right.is_empty() {
            self.details(frame, panels.right, context.as_ref());
        }
        self.status(frame, status, fleet);
        self.overlay(frame, &mut geometry);
        geometry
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

    fn status(&self, frame: &mut Frame, status: Rect, fleet: &FleetState) {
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
        frame: &mut Frame,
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
        frame: &mut Frame,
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

    fn tree(&self, frame: &mut Frame, area: Rect, fleet: &FleetState, hits: &mut Vec<(Rect, Hit)>) {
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
        frame: &mut Frame,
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

    #[expect(
        clippy::too_many_lines,
        reason = "context panel projects plan, session, and presence in one pass"
    )]
    fn details(&self, frame: &mut Frame, area: Rect, context: Option<&ThreadContext>) {
        let ink = &self.roles;
        frame.render_widget(Clear, area);
        frame.render_widget(
            Block::new()
                .borders(Borders::LEFT)
                .border_style(ink.hairline)
                .bg(ink.sidebar)
                .fg(ink.text),
            area,
        );
        let mut lines = vec![
            Line::from("CONTEXT").bold().fg(ink.accent_text),
            Line::default(),
        ];
        if let Some(context) = context {
            let session = &context.session;
            lines.push(
                Line::from(format!(
                    "PLAN   {}/{}",
                    context.plan_completed(),
                    context.plan_total()
                ))
                .bold()
                .fg(ink.muted),
            );
            lines.extend(context.plan.iter().map(|entry| plan(entry, ink)));
            lines.extend([Line::default(), Line::from("SESSION").bold().fg(ink.muted)]);
            let worktree = session
                .worktree
                .as_deref()
                .and_then(|path| path.rsplit('/').next());
            for (label, value) in [
                ("Status", Some(format!("{:?}", context.status))),
                ("Harness", session.harness.as_deref().map(str::to_owned)),
                (
                    "Model",
                    session.settings.model.as_deref().map(str::to_owned),
                ),
                (
                    "Thinking",
                    session.settings.thinking.as_deref().map(str::to_owned),
                ),
                ("Worktree", worktree.map(str::to_owned)),
            ] {
                if let Some(value) = value {
                    lines.push(Line::from(vec![
                        format!("{label:<10}").fg(ink.muted),
                        value.into(),
                    ]));
                }
            }
            lines.extend([
                Line::default(),
                Line::from("PRESENCE").bold().fg(ink.muted),
                Line::from(format!("● {:?}", session.presence)).fg(ink.info),
            ]);
        } else {
            lines.push(Line::from("No session selected"));
        }
        frame.render_widget(
            Paragraph::new(lines).wrap(Wrap { trim: false }),
            inset(area, 2),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{Focus, Panels, Rect, dock_visible};
    #[test]
    fn docks_keep_reading_space_and_drawers_overlay() {
        for (width, context, left, right) in [
            (109, None, 0, 0),
            (110, None, 30, 0),
            (139, Some(true), 0, 30),
            (140, Some(true), 30, 30),
            (167, None, 30, 0),
            (168, None, 36, 36),
        ] {
            let panels = Panels::new(Rect::new(0, 0, width, 40), context, None, Focus::Composer);
            assert_eq!((panels.left.width, panels.right.width), (left, right));
            assert!(panels.chat.width >= 80);
        }
        let narrow = Rect::new(0, 0, 92, 30);
        let panels = Panels::new(narrow, None, None, Focus::Sidebar);
        assert_eq!(panels.chat, narrow);
        assert!(!panels.left.is_empty());
        assert_eq!(dock_visible(130, None, Some(false)), (false, false));
        assert_eq!(dock_visible(130, Some(true), Some(true)), (true, false));
    }
}
