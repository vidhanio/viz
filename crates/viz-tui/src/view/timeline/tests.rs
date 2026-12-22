#![expect(
    clippy::too_many_lines,
    clippy::wildcard_enum_match_arm,
    reason = "timeline scenarios project fixture items and keep related assertions together"
)]

use std::collections::BTreeSet;

use base64::Engine as _;
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use viz_app::{
    Fixture, PromptItem, SubagentLink, ToolView,
    presentation::{DiffPreview, ToolOutputPreview},
    protocol::{
        AttachmentRef, EntryId, PlanEntry, PlanPriority, PlanStatus, ThreadId, ThreadRef, ToolKind,
        ToolStatus, TurnOrigin, TurnOutcome,
    },
    theme::{Appearance, Scheme},
    timeline::{PlanCard, TimelineItem},
};

use super::{Build, Document, SPINNER, VisualRow, duration};
use crate::{
    App, Geometry, Msg,
    app::Hit,
    images::{AttachmentKey, Images, decode_attachment_data},
    view::text::test_ink,
};

fn build<'a>(
    fixture: &'a Fixture,
    expanded: Option<&'a BTreeSet<EntryId>>,
    images: &'a Images,
    ink: &'a crate::view::text::Ink,
    width: usize,
) -> Build<'a> {
    Build {
        fleet: &fixture.fleet,
        key: Some(&fixture.active_key),
        expanded,
        images,
        ink,
        width,
    }
}

fn row_text(row: &VisualRow) -> String {
    match row {
        VisualRow::Text { spans, .. } => spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>(),
        VisualRow::Image { name, .. } => format!("<image:{name}>"),
    }
}

fn texts(document: &Document) -> Vec<String> {
    document.rows.iter().map(row_text).collect()
}

fn fixture_entry_id(number: u64) -> EntryId {
    EntryId::parse(&format!("ent_01900000-0000-7000-8000-{number:012}")).expect("entry id")
}

#[test]
fn transcript_rows_fit_and_link_tools_thoughts_and_subagents() {
    let fixture = Fixture::new();
    let ink = test_ink(Appearance::Dark);
    let images = Images::headless();
    let context = build(&fixture, None, &images, &ink, 80);
    let document = Document::build(&context);
    let rendered = texts(&document);
    for item in fixture.timeline().iter_items() {
        let (entry, marker) = match item {
            TimelineItem::Tool(tool) => (&tool.entry_id, ""),
            TimelineItem::Thought(thought) => (&thought.entry_id, "Thought"),
            _ => continue,
        };
        let hit = document
            .hits
            .iter()
            .find(|hit| matches!(&hit.hit, Hit::Toggle(id) if id == entry))
            .expect("collapsible item is clickable");
        assert!(
            rendered[hit.start..hit.end].join("\n").contains(marker),
            "{rendered:#?}"
        );
    }
    assert!(
        rendered
            .iter()
            .any(|line| line.contains("◉ Extract parser state machine"))
    );
    for line in &rendered {
        assert!(
            unicode_width::UnicodeWidthStr::width(line.as_str()) <= 80 || line.starts_with('<'),
            "row overflow: {line}"
        );
    }

    let mut synthetic = Document::default();
    let subagent = SubagentLink {
        entry_id: fixture_entry_id(900),
        child: ThreadRef {
            env: "studio".into(),
            thread_id: ThreadId::parse("thr_01900000-0000-7000-8000-000000000004")
                .expect("thread id"),
        },
        title: "Peer review resolver".into(),
        outcome: TurnOutcome::Completed,
        summary: "Reviewed.".into(),
    };
    synthetic.push_subagent(&context, &subagent);
    assert!(synthetic.hits.iter().any(|hit| matches!(
        &hit.hit,
        Hit::Open(key)
            if key.id == subagent.child.thread_id && key.env == fixture.studio_env
    )));
}

#[test]
fn thought_and_tool_cards_expand_and_collapse_from_hit_targets_and_keyboard() {
    let fixture = Fixture::new();
    let ink = test_ink(Appearance::Dark);
    let images = Images::headless();
    let model = fixture.timeline();
    let tool_entry = model
        .iter_items()
        .find_map(|item| match item {
            TimelineItem::Tool(tool) if tool.kind == ToolKind::Edit => Some(tool.entry_id.clone()),
            _ => None,
        })
        .expect("edit entry");
    let long_thought = EntryId::new();
    let mut synthetic = Document::default();
    let context = build(&fixture, None, &images, &ink, 40);
    let thought = tests_support::thought(&long_thought, "line one\nline two\nline three");
    synthetic.push_item(&context, &TimelineItem::Thought(thought));
    let collapsed_rows = texts(&synthetic);
    assert_eq!(collapsed_rows, ["   + Thought: line one"]);
    let mut expanded = BTreeSet::new();
    let _ignored = expanded.insert(long_thought.clone());
    let mut open = Document::default();
    open.push_item(
        &build(&fixture, Some(&expanded), &images, &ink, 40),
        &TimelineItem::Thought(tests_support::thought(
            &long_thought,
            "line one\nline two\nline three",
        )),
    );
    let expanded_rows = texts(&open);
    assert!(expanded_rows.len() > collapsed_rows.len());
    assert!(expanded_rows.iter().any(|line| line.contains("line three")));
    assert_eq!(expanded_rows[0], "   - Thought");

    let fixture2 = Fixture::new();
    let mut app = App::new(
        fixture2.local_env.clone(),
        &Scheme::default_for(Appearance::Dark),
    );
    let _ignored = app.reduce(Msg::Open(fixture2.active_key.clone()), &fixture2.fleet);
    let _ignored = app.reduce(
        Msg::Rendered(Geometry {
            area: Rect::new(0, 0, 130, 40),
            hits: vec![(Rect::new(0, 0, 12, 1), Hit::Toggle(tool_entry.clone()))],
            max_scroll: 0,
            sidebar_rect: Rect::default(),
            context_rect: Rect::default(),
            context_max_scroll: 0,
            form_safe: None,
            visible_attachments: Vec::new(),
            focus_scroll: None,
        }),
        &fixture2.fleet,
    );
    let _ignored = app.reduce(
        Msg::Input(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 2,
            row: 0,
            modifiers: KeyModifiers::NONE,
        })),
        &fixture2.fleet,
    );
    assert_eq!(app.selected_entry, Some(tool_entry.clone()));
    assert!(
        app.expanded
            .get(&fixture2.active_key)
            .is_some_and(|set| set.contains(&tool_entry))
    );
    let _ignored = app.reduce(
        Msg::Input(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 2,
            row: 0,
            modifiers: KeyModifiers::NONE,
        })),
        &fixture2.fleet,
    );
    assert!(
        !app.expanded
            .get(&fixture2.active_key)
            .is_some_and(|set| set.contains(&tool_entry))
    );

    for (code, modifiers) in [
        (KeyCode::Char('x'), KeyModifiers::CONTROL),
        (KeyCode::Char('x'), KeyModifiers::NONE),
    ] {
        let _ignored = app.reduce(
            Msg::Input(Event::Key(KeyEvent::new(code, modifiers))),
            &fixture2.fleet,
        );
    }
    assert_eq!(app.selected_entry, Some(tool_entry.clone()));
    assert!(
        app.expanded
            .get(&fixture2.active_key)
            .is_some_and(|set| set.contains(&tool_entry)),
        "the keyboard expands the last selected tool"
    );
}

fn tool(kind: ToolKind, title: &str) -> ToolView {
    ToolView {
        entry_id: EntryId::new(),
        title: title.into(),
        kind,
        status: ToolStatus::Completed,
        command: None,
        path: None,
        output: ToolOutputPreview::default(),
        diff: DiffPreview::default(),
    }
}

fn tool_rows(tool: &ToolView, expanded: Option<&BTreeSet<EntryId>>, width: usize) -> Vec<String> {
    let fixture = Fixture::new();
    let ink = test_ink(Appearance::Dark);
    let images = Images::headless();
    let mut document = Document::default();
    document.push_tool(&build(&fixture, expanded, &images, &ink, width), tool);
    texts(&document)
}

#[test]
fn a_tool_without_output_worth_showing_is_one_line() {
    for (kind, title, path, expected) in [
        (
            ToolKind::Read,
            "",
            Some("src/lib.rs"),
            "   → Read src/lib.rs",
        ),
        (
            ToolKind::Read,
            "lib.rs",
            Some("src/lib.rs"),
            "   → Read lib.rs",
        ),
        (
            ToolKind::Edit,
            "Edit executor.rs",
            Some("src/a.rs"),
            "   ← Edit executor.rs src/a.rs",
        ),
        (ToolKind::Search, "Find `foo`", None, "   ✱ Find foo"),
        (ToolKind::Fetch, "", None, "   % Fetch"),
        (ToolKind::Other, "browser", None, "   ⚙ Tool browser"),
    ] {
        let mut view = tool(kind, title);
        view.path = path.map(ToOwned::to_owned);
        view.output.lines = vec!["noise".into()];
        assert_eq!(tool_rows(&view, None, 60), [expected]);
        let expanded = BTreeSet::from([view.entry_id.clone()]);
        assert_eq!(
            tool_rows(&view, Some(&expanded), 60),
            [expected, "     noise"]
        );
    }
}

#[test]
fn running_and_failed_tools_stand_out_without_labels() {
    let mut view = tool(ToolKind::Read, "Read config");
    view.status = ToolStatus::Running;
    assert_eq!(
        tool_rows(&view, None, 60),
        [format!("   {SPINNER} Read config")]
    );
    view.status = ToolStatus::Failed;
    view.output.lines = (1..=5).map(|line| format!("why {line}")).collect();
    assert_eq!(
        tool_rows(&view, None, 60),
        ["   → Read config", "     why 1", "     why 2", "     why 3"],
        "a failure shows its reason unasked"
    );
}

#[test]
fn commands_show_a_short_block_that_expands() {
    let mut view = tool(ToolKind::Bash, "Run the tests");
    view.command = Some("cargo test".into());
    assert_eq!(tool_rows(&view, None, 60), ["   $ cargo test"]);
    view.output = ToolOutputPreview {
        lines: (1..=8).map(|line| format!("out {line}")).collect(),
        omitted: 2,
        truncated: false,
    };
    let collapsed = tool_rows(&view, None, 60);
    assert_eq!(collapsed[1], "┃  # Run the tests");
    assert_eq!(collapsed[2], "┃  $ cargo test");
    assert!(collapsed.contains(&"┃  out 6".to_owned()));
    assert!(!collapsed.contains(&"┃  out 7".to_owned()));
    assert!(collapsed.contains(&"┃  … +4 lines".to_owned()));

    let expanded = BTreeSet::from([view.entry_id.clone()]);
    let open = tool_rows(&view, Some(&expanded), 60);
    assert!(open.contains(&"┃  out 8".to_owned()));
    assert!(open.contains(&"┃  … +2 lines".to_owned()));

    view.title = "`cargo test`".into();
    assert!(
        !tool_rows(&view, None, 60).join("\n").contains('#'),
        "a title repeating the command is dropped"
    );
}

#[test]
fn durations_read_at_a_glance() {
    for (milliseconds, expected) in [
        (-5, "0ms"),
        (850, "850ms"),
        (12_400, "12s"),
        (184_000, "3m 4s"),
        (3_720_000, "1h 2m"),
    ] {
        assert_eq!(duration(milliseconds), expected);
    }
}

#[test]
fn plans_render_as_a_checklist() {
    let fixture = Fixture::new();
    let ink = test_ink(Appearance::Dark);
    let images = Images::headless();
    let context = build(&fixture, None, &images, &ink, 60);
    let mut document = Document::default();
    document.push_plan(
        &context,
        &PlanCard {
            entry_id: EntryId::new(),
            entries: vec![
                PlanEntry {
                    content: "Finished".into(),
                    priority: PlanPriority::High,
                    status: PlanStatus::Completed,
                },
                PlanEntry {
                    content: "Active".into(),
                    priority: PlanPriority::Medium,
                    status: PlanStatus::InProgress,
                },
                PlanEntry {
                    content: "Later".into(),
                    priority: PlanPriority::Low,
                    status: PlanStatus::Pending,
                },
            ],
            completed: 1,
            total: 3,
            in_progress: 1,
        },
    );
    assert_eq!(
        texts(&document),
        ["   [✓] Finished", "   [•] Active", "   [ ] Later"]
    );
}

#[test]
fn prompt_image_attachments_show_fallback_or_inline_rows() {
    let fixture = Fixture::new();
    let ink = test_ink(Appearance::Dark);
    let attachment = AttachmentRef {
        digest: "digest-image".into(),
        name: "shot.png".into(),
        mime: "image/png".into(),
        size: 16,
    };
    let prompt = PromptItem {
        entry_id: None,
        text: "Look at this".into(),
        attachments: vec![attachment.clone()],
        origin: TurnOrigin::User,
    };
    let headless = Images::headless();
    let mut document = Document::default();
    document.push_prompt(&build(&fixture, None, &headless, &ink, 60), &prompt);
    assert!(
        document
            .rows
            .iter()
            .any(|row| matches!(row, VisualRow::Image { name, height, .. } if name == "shot.png" && *height == 1)),
        "uncached image keeps a stable placeholder row below the prompt"
    );
    assert_eq!(document.attachments.len(), 1);
    assert_eq!(document.attachments[0].start, 3);

    let mut png = Vec::new();
    image::RgbImage::from_pixel(3, 2, image::Rgb([10, 20, 30]))
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .expect("encode png");
    let encoded = base64::engine::general_purpose::STANDARD.encode(&png);
    let mut images = Images::halfblocks();
    let asset = decode_attachment_data(&encoded, images.picker_clone().as_ref()).expect("asset");
    images.insert_attachment(
        AttachmentKey::new(&fixture.active_key, attachment.digest),
        asset,
    );
    let mut inline = Document::default();
    inline.push_prompt(&build(&fixture, None, &images, &ink, 60), &prompt);
    assert!(
        inline
            .rows
            .iter()
            .any(|row| matches!(row, VisualRow::Image { .. }))
    );
    assert!(inline.total_height > 1);
    assert_eq!(inline.attachments.len(), 1);
    assert_eq!(inline.attachments[0].start, 3);
}

#[test]
fn long_tool_titles_are_clipped_to_the_transcript() {
    let view = tool(
        ToolKind::Edit,
        &format!("Edit {}", "very-long-file-name-".repeat(10)),
    );
    let rows = tool_rows(&view, None, 40);
    assert_eq!(rows.len(), 1);
    assert!(unicode_width::UnicodeWidthStr::width(rows[0].as_str()) <= 40);
}

mod tests_support {
    use viz_app::{protocol::EntryId, timeline::ThoughtItem};

    pub(super) fn thought(entry_id: &EntryId, text: &str) -> ThoughtItem {
        ThoughtItem {
            entry_id: entry_id.clone(),
            text: text.into(),
            streaming: false,
        }
    }
}
