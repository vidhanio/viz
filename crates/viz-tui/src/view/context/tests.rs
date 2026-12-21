#![expect(
    clippy::too_many_lines,
    reason = "context projection scenarios keep section assertions together"
)]

use ratatui::{Terminal, backend::TestBackend};
use viz_app::{
    Fixture, ThreadContext, ThreadKey,
    protocol::{
        HarnessPresence, HarnessProbeState, PlanEntry, PlanPriority, PlanStatus, ThreadId,
        ThreadStatus,
    },
    theme::Appearance,
};

use super::{
    build_rows,
    format::{presence_spans, probe_spans, status_glyph},
    render_panel,
};
use crate::{
    app::Hit,
    images::Images,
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

#[test]
fn active_context_renders_every_projection_section_and_clickable_subagents() {
    let fixture = Fixture::new();
    let ink = test_ink(Appearance::Dark);
    let context = fixture.context().expect("fixture context");
    let rows = build_rows(
        Some(&context),
        &fixture.fleet,
        &Images::headless(),
        Appearance::Dark,
        &ink,
        32,
    );
    for row in &rows {
        assert!(
            width_of(&row.spans) <= 32,
            "row overflow {:?}",
            row_text(row)
        );
    }
    let rendered = rows_text(&rows).join("\n");
    for expected in [
        "CONTEXT",
        "PLAN  1/3",
        "Inspect the resolver",
        "[H]",
        "SUBAGENTS",
        "Extract parser state machine",
        "Peer review resolver",
        "@studio",
        "CONTEXT & COST",
        "48%",
        "96.0k / 200.0k tokens",
        "in 12.0k",
        "out 2.4k",
        "cached 48.0k",
        "$0.4200",
        "SESSION",
        "Claude Code",
        "Ready",
        "claude-opus-4",
        "high",
        "mode=code",
        "/home/viz/work/viz",
    ] {
        assert!(
            rendered.contains(expected),
            "missing {expected:?} in:\n{rendered}"
        );
    }
    let flat: String = rendered
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect();
    assert!(
        flat.contains("/home/viz/.local/state/viz/worktrees/viz/refactor-session-resolver"),
        "worktree path missing:\n{rendered}"
    );
    assert!(
        !rendered.contains("BOT"),
        "non-bot context must omit BOT:\n{rendered}"
    );
    let clickable: std::collections::BTreeSet<_> = rows
        .iter()
        .filter_map(|row| match row.hit.as_ref() {
            Some(Hit::Open(key)) => Some(key.clone()),
            _ => None,
        })
        .collect();
    for subagent in &context.subagents {
        assert!(
            clickable.contains(&subagent.key),
            "missing click target {:?}",
            subagent.key
        );
    }
}

#[test]
fn bot_context_renders_read_only_status_and_next_timer_without_queue() {
    let fixture = Fixture::new();
    let ink = test_ink(Appearance::Dark);
    let bot_key = ThreadKey::new(fixture.local_env.clone(), fixture_thread(7));
    let context =
        ThreadContext::project(&fixture.fleet, &bot_key, &fixture.timers).expect("bot context");
    let rows = build_rows(
        Some(&context),
        &fixture.fleet,
        &Images::headless(),
        Appearance::Dark,
        &ink,
        32,
    );
    let rendered = rows_text(&rows).join("\n");
    for expected in ["BOT", "Maya (maya)", "online", "Next timer"] {
        assert!(
            rendered.contains(expected),
            "missing {expected:?} in:\n{rendered}"
        );
    }
    let flat: String = rendered
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect();
    assert!(
        flat.contains("/home/viz/.local/state/viz/bots/maya"),
        "{rendered}"
    );
    let squashed = rendered.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(squashed.contains("Check the deployment"), "{rendered}");
    assert!(
        squashed.contains("one-shot · 2023-11-14 23:13 UTC"),
        "{rendered}"
    );
    assert!(
        !rendered.contains("QUEUE"),
        "no queue section allowed:\n{rendered}"
    );
    assert!(
        !rendered.contains("Delete"),
        "read-only bot panel:\n{rendered}"
    );
    assert!(
        !rendered.contains("Edit"),
        "read-only bot panel:\n{rendered}"
    );
    for row in &rows {
        assert!(width_of(&row.spans) <= 32);
    }

    let offline_key = ThreadKey::new(fixture.local_env.clone(), fixture_thread(7));
    let mut fleet = fixture.fleet.clone();
    let env = fleet
        .envs
        .iter_mut()
        .find(|env| env.id == fixture.local_env)
        .expect("local env");
    let mut snapshot = env.workspace.snapshot().expect("snapshot").clone();
    snapshot.bots[0].discord_connected = false;
    env.workspace = viz_app::Workspace::from_snapshot(snapshot);
    let offline = ThreadContext::project(&fleet, &offline_key, &[]).expect("offline bot");
    let rows = build_rows(
        Some(&offline),
        &fleet,
        &Images::headless(),
        Appearance::Dark,
        &ink,
        32,
    );
    let rendered = rows_text(&rows).join("\n");
    assert!(rendered.contains("offline"), "{rendered}");
    assert!(rendered.contains("Next timer"), "{rendered}");
}

#[test]
fn presence_probe_and_subagent_status_glyphs_cover_every_variant() {
    let ink = test_ink(Appearance::Light);
    let labels = |spans: Vec<ratatui::text::Span<'static>>| {
        spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>()
    };
    assert!(labels(probe_spans(None, &ink)).contains('—'));
    assert!(labels(probe_spans(Some(&HarnessProbeState::Unprobed), &ink)).contains("Unprobed"));
    assert!(labels(probe_spans(Some(&HarnessProbeState::Probing), &ink)).contains("Probing"));
    assert!(labels(probe_spans(Some(&HarnessProbeState::Ready), &ink)).contains("Ready"));
    assert!(
        labels(probe_spans(
            Some(&HarnessProbeState::Stale {
                message: "timed out".into()
            }),
            &ink
        ))
        .contains("Stale — timed out")
    );
    assert!(
        labels(probe_spans(
            Some(&HarnessProbeState::NeedsAuth {
                message: "login".into()
            }),
            &ink
        ))
        .contains("NeedsAuth — login")
    );
    assert!(
        labels(probe_spans(
            Some(&HarnessProbeState::Unavailable {
                message: "missing".into()
            }),
            &ink
        ))
        .contains("Unavailable — missing")
    );
    for (presence, expected) in [
        (HarnessPresence::Closed, "Closed"),
        (HarnessPresence::Opening, "Opening"),
        (HarnessPresence::Ready, "Ready"),
    ] {
        assert!(labels(presence_spans(presence, &ink)).contains(expected));
    }
    for (status, glyph) in [
        (ThreadStatus::Working, '●'),
        (ThreadStatus::Steering, '◆'),
        (ThreadStatus::WaitingQuestion, '?'),
        (ThreadStatus::Idle, '✓'),
        (ThreadStatus::Error, '!'),
    ] {
        let rendered = labels(vec![status_glyph(status, &ink)]);
        assert!(rendered.contains(glyph), "{status:?} -> {rendered:?}");
    }
}

#[test]
fn panel_renders_in_test_backend_and_records_subagent_hits() {
    let fixture = Fixture::new();
    let ink = test_ink(Appearance::Dark);
    let context = fixture.context();
    let mut terminal = Terminal::new(TestBackend::new(36, 48)).expect("terminal");
    let mut hits = Vec::new();
    terminal
        .draw(|frame| {
            render_panel(
                frame,
                frame.area(),
                context.as_ref(),
                &fixture.fleet,
                &Images::headless(),
                Appearance::Dark,
                &ink,
                0,
                &mut hits,
            );
        })
        .expect("render panel");
    let buffer = terminal.backend().buffer();
    let text: String = buffer
        .content
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect();
    assert!(text.contains("CONTEXT"));
    assert!(text.contains("PLAN"));
    assert!(text.contains("SUBAGENTS"));
    assert!(text.contains("SESSION"));
    assert!(!text.contains("BOT"));
    assert!(hits.len() >= 2);
    for (rect, hit) in &hits {
        assert!(matches!(hit, Hit::Open(_)));
        assert!(rect.y < 48 && rect.height > 0);
        assert!(rect.right() <= 36);
    }
    for width in [1, 2, 4, 8, 12, 20, 32] {
        let rows = build_rows(
            context.as_ref(),
            &fixture.fleet,
            &Images::headless(),
            Appearance::Light,
            &ink,
            width,
        );
        for row in rows {
            assert!(
                width_of(&row.spans) <= width,
                "width {width} overflow: {:?}",
                row_text(&row)
            );
        }
    }
    let empty = build_rows(
        None,
        &fixture.fleet,
        &Images::headless(),
        Appearance::Dark,
        &ink,
        20,
    );
    assert!(rows_text(&empty).join("\n").contains("No session selected"));
}

#[test]
fn inline_brand_mark_renders_when_graphics_are_available() {
    let fixture = Fixture::new();
    let ink = test_ink(Appearance::Dark);
    let context = fixture.context();
    let buffer = |images: &Images| {
        let mut terminal = Terminal::new(TestBackend::new(36, 48)).expect("terminal");
        let mut hits = Vec::new();
        terminal
            .draw(|frame| {
                render_panel(
                    frame,
                    frame.area(),
                    context.as_ref(),
                    &fixture.fleet,
                    images,
                    Appearance::Dark,
                    &ink,
                    0,
                    &mut hits,
                );
            })
            .expect("render panel");
        (0..48)
            .map(|row| {
                (0..36)
                    .map(|column| terminal.backend().buffer()[(column, row)].symbol())
                    .collect::<String>()
            })
            .find(|row| row.contains("Harness"))
            .expect("harness row")
    };
    let headless = buffer(&Images::headless());
    assert!(headless.contains("✳  Claude Code"), "{headless:?}");
    assert!(!headless.contains('▀'), "{headless:?}");
    let inline = buffer(&Images::halfblocks());
    assert!(inline.contains("Claude Code"), "{inline:?}");
    assert!(
        inline.contains('▀'),
        "inline brand protocol must paint halfblock cells: {inline:?}"
    );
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
                    &Images::headless(),
                    Appearance::Dark,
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
        let indicator = (0..12).any(|row| terminal.backend().buffer()[(33, row)].symbol() == "┃");
        (rows, hits, max_scroll, indicator)
    };
    let (top_rows, top_hits, max_scroll, indicator) = render(0);
    let top_text = top_rows.join("\n");
    assert!(max_scroll > 10, "long plan must overflow the panel");
    assert!(indicator, "overflowed panel shows a scroll indicator");
    assert!(top_text.contains("Plan step 0"));
    assert!(!top_text.contains("SUBAGENTS"));
    assert!(
        !top_hits.iter().any(|(_, hit)| matches!(hit, Hit::Open(_))),
        "subagent hits are absent while offscreen"
    );
    assert!(
        (0..=max_scroll).any(|scroll| render(scroll).0.join("\n").contains("SESSION")),
        "session section is reachable by scrolling"
    );
    let (sub_scroll, scrolled_rows, scrolled_hits) = (0..=max_scroll)
        .find_map(|scroll| {
            let (rows, hits, _, _) = render(scroll);
            let text = rows.join("\n");
            (text.contains("SUBAGENTS") && hits.iter().any(|(_, hit)| matches!(hit, Hit::Open(_))))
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
        let (_, next_hits, _, _) = render(sub_scroll + 1);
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
