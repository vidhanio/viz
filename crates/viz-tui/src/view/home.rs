//! The screen without a thread: logo, prompt, and recent threads.

use ratatui::{Frame, layout::Rect, style::Stylize as _, text::Line};

use super::{Geometry, Render, pair, row};
use crate::{App, app::Hit};

const LOGO: [&str; 3] = ["█ █ ▀ ▀▀█", "█ █ █ ▄▀ ", " ▀  ▀ ▀▀▀"];
const PROMPT_WIDTH: u16 = 75;
const RECENT: usize = 5;

impl App {
    /// Paints the home screen into `lane` and returns the prompt's area.
    pub(super) fn home(
        &self,
        frame: &mut Frame<'_>,
        lane: Rect,
        render: Render<'_>,
        geometry: &mut Geometry,
    ) -> Rect {
        let ink = &self.roles;
        let width = lane.width.min(PROMPT_WIDTH);
        let column = Rect {
            x: lane.x + (lane.width - width) / 2,
            width,
            ..lane
        };
        let prompt_height = self
            .composer_height(width, render)
            .min(lane.height.saturating_sub(1));
        let above = lane.height.saturating_sub(prompt_height + 1) / 2;
        let composer = Rect {
            y: lane.y + above,
            height: prompt_height,
            ..column
        };
        if above >= 5 {
            for (line, offset) in LOGO.iter().zip([5, 4, 3]) {
                let slot = Rect {
                    y: composer.y - offset,
                    height: 1,
                    ..column
                };
                frame.render_widget(Line::from(*line).fg(ink.text_strong).centered(), slot);
            }
        }
        self.composer_card(frame, composer, render, &mut geometry.hits);
        let footer = Rect {
            y: composer.bottom(),
            height: 1.min(lane.height),
            ..column
        };
        self.footer(frame, footer, render.fleet, None, &mut geometry.hits);
        let list = Rect {
            y: footer.y.saturating_add(3),
            height: lane.bottom().saturating_sub(footer.y.saturating_add(4)),
            ..super::inset(column, 2)
        };
        let threads = crate::threads::items(render.fleet, None);
        for (index, item) in threads
            .into_iter()
            .take(RECENT.min(usize::from(list.height)))
            .enumerate()
        {
            let slot = row(list, u16::try_from(index).unwrap_or(u16::MAX));
            pair(
                frame,
                slot,
                Line::from(vec![
                    self.thread_dot(&item.value, render.fleet),
                    "  ".into(),
                    item.label.fg(ink.text_secondary),
                ]),
                Line::from(item.hint).fg(ink.faint),
            );
            geometry.hits.push((slot, Hit::Open(item.value)));
        }
        composer
    }
}
