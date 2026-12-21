mod overlay;
mod timeline;
use ratatui::{
    Frame,
    layout::{
        Constraint::{Length, Min},
        Layout, Margin, Rect,
    },
    style::{Color, Style, Stylize as _},
    text::{Line, Span},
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

#[derive(Default, Debug)]
pub struct Geometry {
    pub(crate) area: Rect,
    pub(crate) hits: Vec<(Rect, Hit)>,
    pub(crate) max_scroll: usize,
}
struct Panels {
    left: Rect,
    right: Rect,
    chat: Rect,
}
impl Panels {
    fn new(body: Rect, context: Option<bool>, focus: Focus) -> Self {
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
        let right = context.unwrap_or(width >= 168);
        let left = width >= 140 || !right;
        let dock = if width >= 168 { 36 } else { 30 };
        let [left, chat, right] = Layout::horizontal([
            Length(if left { dock } else { 0 }),
            Min(0),
            Length(if right { dock } else { 0 }),
        ])
        .areas(body);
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
        let panels = Panels::new(body, self.context, self.focus);
        let lane = inset(panels.chat, 2);
        let [timeline, composer, gap] =
            Layout::vertical([Min(0), Length(7), Length(1)]).areas(lane);
        self.timeline(frame, timeline, fleet, &mut geometry);
        self.composer_card(frame, composer, context.as_ref(), self.busy(fleet));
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
        self.overlay(frame, &mut geometry.hits);
        geometry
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
        let rows = self.sidebar.rows(fleet);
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

    fn composer_card(
        &self,
        frame: &mut Frame,
        area: Rect,
        context: Option<&ThreadContext>,
        busy: bool,
    ) {
        let ink = &self.roles;
        let border = if busy { ink.steer } else { ink.border_control };
        let block = Block::bordered()
            .border_type(ratatui::widgets::BorderType::Rounded)
            .title(if busy { " ◆ Steering " } else { " Prompt " })
            .border_style(border)
            .bg(ink.surface);
        let [input, meta] =
            Layout::vertical([Min(0), Length(1)]).areas(inset(block.inner(area), 1));
        frame.render_widget(block, area);
        frame.render_widget(&self.composer, input);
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
        pair(
            frame,
            meta,
            Line::from(parts),
            Line::from(vec![
                " Enter ".bg(ink.chip_fill),
                if busy { " steer  " } else { " send  " }.fg(border),
                " Ctrl+P ".bg(ink.chip_fill),
                "  ".into(),
                " F1 ".bg(ink.chip_fill),
            ]),
        );
    }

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
                ("Harness", session.harness.as_deref()),
                ("Model", session.settings.model.as_deref()),
                ("Thinking", session.settings.thinking.as_deref()),
                ("Worktree", worktree),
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
    use super::{Focus, Panels, Rect};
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
            let panels = Panels::new(Rect::new(0, 0, width, 40), context, Focus::Composer);
            assert_eq!((panels.left.width, panels.right.width), (left, right));
            assert!(panels.chat.width >= 80);
        }
        let narrow = Rect::new(0, 0, 92, 30);
        let panels = Panels::new(narrow, None, Focus::Sidebar);
        assert_eq!(panels.chat, narrow);
        assert!(!panels.left.is_empty());
    }
}
