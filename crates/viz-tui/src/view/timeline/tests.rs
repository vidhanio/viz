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
    EntrylessTurnItem, Fixture, PromptItem, SubagentLink, ToolView,
    presentation::{DiffPreview, ToolOutputPreview},
    protocol::{
        AttachmentRef, EntryId, PlanEntry, PlanPriority, PlanStatus, ThreadId, ThreadRef, ToolKind,
        ToolStatus, TurnOrigin, TurnOutcome,
    },
    theme::{Appearance, Scheme},
    timeline::{PlanCard, TimelineItem},
};

use super::{Build, Document, VisualRow, style::kind_look};
use crate::{
    App, Geometry, Msg,
    app::Hit,
    images::{AttachmentKey, Images, decode_attachment_data},
    keymap::{self, Command},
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
        selected: None,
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
fn single_pass_layout_records_header_targets_and_cross_env_subagent_card() {
    let fixture = Fixture::new();
    let ink = test_ink(Appearance::Dark);
    let images = Images::headless();
    let model = fixture.timeline();
    let edit_entry = model
        .iter_items()
        .find_map(|item| match item {
            TimelineItem::Tool(tool) if tool.kind == ToolKind::Edit => Some(tool.entry_id.clone()),
            _ => None,
        })
        .expect("fixture edit tool");
    let thought_entry = model
        .iter_items()
        .find_map(|item| match item {
            TimelineItem::Thought(thought) => Some(thought.entry_id.clone()),
            _ => None,
        })
        .expect("fixture thought");
    let document = Document::build(&build(&fixture, None, &images, &ink, 80));
    let rendered = texts(&document);
    let tool_header_row = rendered
        .iter()
        .position(|line| line.contains("✎ Edit") && line.contains("Edit executor.rs"))
        .expect("edit card header");
    let tool_hit = document
        .hits
        .iter()
        .find(|hit| matches!(&hit.hit, Hit::Toggle(id) if *id == edit_entry))
        .expect("edit header hit");
    assert_eq!(tool_hit.start, tool_header_row);
    assert_eq!(tool_hit.end, tool_header_row + 1);
    let thought_row = rendered
        .iter()
        .position(|line| line.contains("Let me inspect the resolver first."))
        .expect("thought row");
    let thought_hit = document
        .hits
        .iter()
        .find(|hit| matches!(&hit.hit, Hit::Toggle(id) if *id == thought_entry))
        .expect("thought header hit");
    assert_eq!(thought_hit.start, thought_row);
    assert_eq!(thought_hit.end, thought_row + 1);

    assert!(rendered.iter().any(|line| line.contains("Plan  1/3")));
    assert!(rendered.iter().any(|line| line.contains("[H]")));
    assert!(rendered.iter().any(|line| line.contains("[M]")));
    assert!(
        rendered
            .iter()
            .any(|line| line.contains("↳ Extract parser state machine"))
    );
    assert!(rendered.iter().any(|line| line.contains("✎ Edit")));
    assert!(rendered.iter().any(|line| line.contains("✓ done")));
    assert!(rendered.iter().any(|line| line.contains("❯ Bash")));
    assert!(
        rendered
            .iter()
            .any(|line| line.contains("$ cargo test -p viz-server --lib"))
    );
    assert!(
        document
            .hits
            .iter()
            .any(|hit| matches!(hit.hit, Hit::Open(_))),
        "subagent card must be clickable"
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
    synthetic.push_subagent(&build(&fixture, None, &images, &ink, 80), &subagent);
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
    assert!(
        collapsed_rows
            .iter()
            .any(|line| line.contains("more lines") || line.contains("lines"))
    );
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
    assert!(collapsed_rows.iter().any(|line| line.contains("▸")));
    assert!(expanded_rows.iter().any(|line| line.contains("▾")));

    let collapsed_edit = Document::build(&build(&fixture, None, &images, &ink, 80));
    let _ignored = expanded.insert(tool_entry.clone());
    let expanded_edit = Document::build(&build(&fixture, Some(&expanded), &images, &ink, 80));
    assert!(texts(&collapsed_edit).iter().any(|line| line.contains("▸")));
    assert!(texts(&expanded_edit).iter().any(|line| line.contains("▾")));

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

    let _ignored = app.reduce(
        Msg::Input(Event::Key(KeyEvent::new(
            KeyCode::Char('e'),
            KeyModifiers::CONTROL,
        ))),
        &fixture2.fleet,
    );
    assert_eq!(
        keymap::lookup(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL)),
        Some(Command::Shared(viz_app::actions::Action::ToggleExpanded))
    );
    assert_eq!(
        viz_app::actions::Action::ToggleExpanded.spec().title,
        "Toggle details"
    );
    assert_eq!(app.selected_entry, Some(tool_entry.clone()));
    assert!(
        app.expanded
            .get(&fixture2.active_key)
            .is_some_and(|set| set.contains(&tool_entry)),
        "Ctrl+E expands the last selected tool card"
    );
}

#[test]
fn every_tool_kind_status_and_preview_has_distinct_card_styling() {
    let fixture = Fixture::new();
    let ink = test_ink(Appearance::Dark);
    let images = Images::headless();
    let context = build(&fixture, None, &images, &ink, 60);
    let kinds = [
        (ToolKind::Read, "Read", "▤"),
        (ToolKind::Edit, "Edit", "✎"),
        (ToolKind::Write, "Write", "✚"),
        (ToolKind::Bash, "Bash", "❯"),
        (ToolKind::Search, "Search", "⌕"),
        (ToolKind::Fetch, "Fetch", "↯"),
        (ToolKind::Plan, "Plan", "☰"),
        (ToolKind::Other, "Tool", "◇"),
    ];
    for (kind, label, glyph) in kinds {
        assert_eq!(kind_look(kind, &ink).label, label);
        assert_eq!(kind_look(kind, &ink).glyph, glyph);
        let tool = ToolView {
            entry_id: EntryId::new(),
            title: format!("{label} preview"),
            kind,
            status: ToolStatus::Running,
            command: (kind == ToolKind::Bash).then(|| "cargo test\nsecond line".into()),
            path: (kind != ToolKind::Bash).then(|| "src/lib.rs".into()),
            output: ToolOutputPreview {
                lines: vec!["first".into(), "second".into(), "third".into()],
                omitted: 2,
                truncated: false,
            },
            diff: DiffPreview::default(),
        };
        let mut document = Document::default();
        document.push_tool(&context, &tool);
        let rendered = texts(&document);
        assert!(
            rendered[0].contains(glyph) && rendered[0].contains(label),
            "{rendered:?}"
        );
        assert!(rendered[0].contains("● running"), "{rendered:?}");
        if kind == ToolKind::Bash {
            assert!(rendered.iter().any(|line| line.contains("$ cargo test")));
        } else {
            assert!(rendered.iter().any(|line| line.contains("src/lib.rs")));
        }
        assert!(rendered.iter().any(|line| line.contains("… 3 more lines")));
        let header_bg = match &document.rows[0] {
            VisualRow::Text { background, .. } => *background,
            VisualRow::Image { .. } => None,
        };
        assert_eq!(header_bg, Some(ink.surface));
    }
    for (status, glyph, label) in [
        (ToolStatus::Running, "●", "running"),
        (ToolStatus::Completed, "✓", "done"),
        (ToolStatus::Failed, "✗", "error"),
    ] {
        let tool = ToolView {
            entry_id: EntryId::new(),
            title: "Status".into(),
            kind: ToolKind::Other,
            status,
            command: None,
            path: None,
            output: ToolOutputPreview::default(),
            diff: DiffPreview::default(),
        };
        let mut document = Document::default();
        document.push_tool(&context, &tool);
        let header = row_text(&document.rows[0]);
        assert!(header.contains(glyph) && header.contains(label), "{header}");
    }
}

#[test]
fn plan_card_renders_glyphs_priorities_and_subagent_outcome() {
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
    let rendered = texts(&document).join("\n");
    assert!(rendered.contains("Plan  1/3"), "{rendered}");
    assert!(rendered.contains("✓ [H] Finished"), "{rendered}");
    assert!(rendered.contains("● [M] Active"), "{rendered}");
    assert!(rendered.contains("○ [L] Later"), "{rendered}");
    let status_glyphs: Vec<char> = document
        .rows
        .iter()
        .filter_map(|row| match row {
            VisualRow::Text { spans, .. } => spans
                .iter()
                .flat_map(|span| span.content.chars())
                .find(|character| matches!(character, '✓' | '●' | '○')),
            VisualRow::Image { .. } => None,
        })
        .collect();
    assert_eq!(status_glyphs, vec!['✓', '●', '○']);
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
    assert_eq!(document.attachments[0].start, 1);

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
    assert_eq!(inline.attachments[0].start, 1);
}

#[test]
fn entryless_turn_and_styles_remain_bounded() {
    let fixture = Fixture::new();
    let ink = test_ink(Appearance::Light);
    let images = Images::headless();
    let context = build(&fixture, None, &images, &ink, 30);
    let mut document = Document::default();
    document.push_entryless(
        &context,
        &EntrylessTurnItem {
            turn_id: viz_app::protocol::TurnId::new(),
            prompt: PromptItem {
                entry_id: None,
                text: "Run the migration check".into(),
                attachments: Vec::new(),
                origin: TurnOrigin::User,
            },
            outcome: TurnOutcome::Failed,
            error: Some("harness exited with status 1".into()),
        },
    );
    let rendered = texts(&document).join("\n");
    assert!(rendered.contains("failed"));
}

#[test]
fn tool_card_honors_diff_path_title_dedupe_and_reserves_status_width() {
    let fixture = Fixture::new();
    let ink = test_ink(Appearance::Dark);
    let images = Images::headless();
    let context = build(&fixture, None, &images, &ink, 80);
    let tool = ToolView {
        entry_id: EntryId::new(),
        title: "Edit executor.rs".into(),
        kind: ToolKind::Edit,
        status: ToolStatus::Completed,
        command: None,
        path: Some("src/a.rs".into()),
        output: ToolOutputPreview::default(),
        diff: DiffPreview {
            path: Some("src/b.rs".into()),
            ..DiffPreview::default()
        },
    };
    let mut document = Document::default();
    document.push_tool(&context, &tool);
    let rendered = texts(&document);
    let header = rendered.first().expect("header");
    assert!(
        header.contains("✎ Edit executor.rs") && !header.contains("Edit  Edit"),
        "title verb duplication removed: {header:?}"
    );
    assert!(rendered.iter().any(|line| line.contains("src/a.rs")));
    assert!(
        rendered.iter().any(|line| line.contains("diff: src/b.rs")),
        "secondary diff path rendered: {rendered:?}"
    );

    let long_title = format!("Edit {}", "very-long-file-name-".repeat(10));
    let long_tool = ToolView {
        entry_id: EntryId::new(),
        title: long_title,
        kind: ToolKind::Edit,
        status: ToolStatus::Failed,
        command: None,
        path: None,
        output: ToolOutputPreview::default(),
        diff: DiffPreview::default(),
    };
    let narrow = build(&fixture, None, &images, &ink, 40);
    let mut long_document = Document::default();
    long_document.push_tool(&narrow, &long_tool);
    let long_header = texts(&long_document)[0].clone();
    assert!(long_header.contains("✗ error"), "{long_header:?}");
    assert!(
        unicode_width::UnicodeWidthStr::width(long_header.as_str()) <= 40,
        "{long_header:?}"
    );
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
