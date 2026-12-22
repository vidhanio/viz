#![expect(
    clippy::too_many_lines,
    reason = "the scrolling scenario keeps its hit-target assertions together"
)]

use ratatui::{Terminal, backend::TestBackend};
use viz_app::{
    Fixture, ThreadContext, ThreadKey,
    protocol::{HarnessProbeState, PlanEntry, PlanPriority, PlanStatus, ThreadId},
    theme::Appearance,
};

use super::{build_rows, render_panel};
use crate::{
    app::Hit,
    view::text::{test_ink, width_of},
};

fn fixture_thread(number: u64) -> ThreadId {
    ThreadId::parse(&format!("thr_01900000-0000-7000-8000-{number:012}"))
        .expect("valid fixture thread id")
}

fn row_text(row: &super::PanelRow) -> String {
    row.spans.iter().map(|span| span.content.as_ref()).collect()
}

fn rows_text(rows: &[super::PanelRow]) -> Vec<String> {
    rows.iter().map(row_text).collect()
}

fn rows(fixture: &Fixture, context: &ThreadContext, width: usize) -> Vec<super::PanelRow> {
    let title = fixture
        .fleet
        .summary(&context.key)
        .map_or("", |summary| summary.title.as_str());
    build_rows(context, title, &test_ink(Appearance::Dark), width)
}

#[test]
fn panel_says_what_the_thread_needs_and_links_its_subagents() {
    let fixture = Fixture::new();
    let context = fixture.context().expect("fixture context");
    let rows = rows(&fixture, &context, 38);
    let rendered = rows_text(&rows).join("\n");
    for expected in [
        "Context",
        "96.0k tokens",
        "48% used",
        "$0.42 spent",
        "Todo",
        "[✓] Inspect the resolver",
        "Subagents",
        "Extract parser state machine",
        "Peer review resolver @studio",
    ] {
        assert!(
            rendered.contains(expected),
            "missing {expected:?} in:\n{rendered}"
        );
    }
    assert!(!rendered.contains("Bot"), "{rendered}");
    let clickable: Vec<_> = rows
        .iter()
        .filter_map(|row| match row.hit.as_ref() {
            Some(Hit::Open(key)) => Some(key),
            _ => None,
        })
        .collect();
    let children: Vec<_> = context.subagents.iter().map(|child| &child.key).collect();
    assert_eq!(clickable, children);
}

#[test]
fn sections_with_nothing_to_say_are_left_out() {
    let fixture = Fixture::new();
    let mut context = fixture.context().expect("fixture context");
    context.usage = None;
    context.subagents.clear();
    for entry in &mut context.plan {
        entry.status = PlanStatus::Completed;
    }
    let rows = build_rows(&context, "Title", &test_ink(Appearance::Dark), 38);
    assert_eq!(rows_text(&rows), ["Title"]);
}

#[test]
fn a_harness_that_needs_help_says_why() {
    let fixture = Fixture::new();
    let mut context = fixture.context().expect("fixture context");
    context.session.probe_state = Some(HarnessProbeState::NeedsAuth {
        message: "run claude login".into(),
    });
    let rendered = rows_text(&rows(&fixture, &context, 38)).join("\n");
    assert!(rendered.contains("run claude login"), "{rendered}");
}

#[test]
fn bot_section_shows_connection_and_next_timer() {
    let fixture = Fixture::new();
    let key = ThreadKey::new(fixture.local_env.clone(), fixture_thread(7));
    let mut context =
        ThreadContext::project(&fixture.fleet, &key, &fixture.timers).expect("bot context");
    let rendered = rows_text(&rows(&fixture, &context, 38)).join("\n");
    for expected in [
        "Bot",
        "Discord connected",
        "Next Nov 14 23:13 UTC",
        "Check the deployment",
    ] {
        assert!(
            rendered.contains(expected),
            "missing {expected:?} in:\n{rendered}"
        );
    }
    context.bot.as_mut().expect("bot").discord_connected = false;
    let offline = rows_text(&rows(&fixture, &context, 38)).join("\n");
    assert!(offline.contains("Discord offline"), "{offline}");
}

#[test]
fn rows_never_overflow_a_narrow_panel() {
    let fixture = Fixture::new();
    let context = fixture.context().expect("fixture context");
    for width in [1, 2, 4, 8, 12, 20, 32] {
        for row in rows(&fixture, &context, width) {
            assert!(
                width_of(&row.spans) <= width,
                "width {width} overflow: {:?}",
                row_text(&row)
            );
        }
    }
}

#[test]
fn long_context_scrolls_to_later_sections_and_translates_hits() {
    let fixture = Fixture::new();
    let ink = test_ink(Appearance::Dark);
    let mut context = fixture.context().expect("fixture context");
    context.plan = (0..30)
        .map(|index| PlanEntry {
            content: format!("Plan step {index}"),
            priority: PlanPriority::Medium,
            status: PlanStatus::Pending,
        })
        .collect();
    let render = |scroll: usize| {
        let mut terminal = Terminal::new(TestBackend::new(36, 12)).expect("terminal");
        let mut hits = Vec::new();
        let mut max_scroll = 0;
        terminal
            .draw(|frame| {
                max_scroll = render_panel(
                    frame,
                    frame.area(),
                    Some(&context),
                    &fixture.fleet,
                    &ink,
                    scroll,
                    &mut hits,
                );
            })
            .expect("render panel");
        let rows: Vec<String> = (0..12)
            .map(|row| {
                (0..36)
                    .map(|column| terminal.backend().buffer()[(column, row)].symbol())
                    .collect()
            })
            .collect();
        (rows, hits, max_scroll)
    };
    let (top_rows, top_hits, max_scroll) = render(0);
    let top_text = top_rows.join("\n");
    assert!(max_scroll > 10, "long plan must overflow the panel");
    assert!(top_text.contains("Plan step 0"));
    assert!(!top_text.contains("Subagents"));
    assert!(
        !top_hits.iter().any(|(_, hit)| matches!(hit, Hit::Open(_))),
        "subagent hits are absent while offscreen"
    );
    let (sub_scroll, scrolled_rows, scrolled_hits) = (0..=max_scroll)
        .find_map(|scroll| {
            let (rows, hits, _) = render(scroll);
            let text = rows.join("\n");
            (text.contains("Subagents") && hits.iter().any(|(_, hit)| matches!(hit, Hit::Open(_))))
                .then_some((scroll, rows, hits))
        })
        .expect("a scroll offset exposes subagents");
    let subagent_hits: Vec<_> = scrolled_hits
        .iter()
        .filter(|(_, hit)| matches!(hit, Hit::Open(_)))
        .collect();
    assert!(!subagent_hits.is_empty());
    for (rect, hit) in &subagent_hits {
        let Hit::Open(key) = hit else {
            continue;
        };
        let row = scrolled_rows
            .get(usize::from(rect.y))
            .expect("hit row inside panel");
        let child = context
            .subagents
            .iter()
            .find(|child| &child.key == key)
            .expect("hit references subagent");
        let prefix: String = child.title.chars().take(8).collect();
        assert!(
            row.contains(&prefix),
            "hit row {row:?} should contain {prefix:?} for scrolled scroll={sub_scroll}"
        );
    }
    if sub_scroll < max_scroll {
        let (_, next_hits, _) = render(sub_scroll + 1);
        for (rect, hit) in &scrolled_hits {
            let Hit::Open(key) = hit else {
                continue;
            };
            if let Some((next_rect, _)) = next_hits
                .iter()
                .find(|(_, other)| matches!(other, Hit::Open(other_key) if other_key == key))
            {
                assert_eq!(
                    next_rect.y,
                    rect.y.saturating_sub(1),
                    "hit targets translate with scroll offset"
                );
            }
        }
    }
}
