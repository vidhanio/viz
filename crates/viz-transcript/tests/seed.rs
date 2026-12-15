use proptest::prelude::*;
use viz_protocol::{
    Body, Compaction, CompactionStatus, Entry, EntryData, EntryId, Plan, PlanContent, PromptCause,
    RunEnd, Segment, ThreadId, ToolCall, ToolCallStatus, TranscriptEntry,
};
use viz_transcript::Seed;

const fn transcript(body: Body) -> EntryData {
    EntryData::Transcript(TranscriptEntry {
        key: String::new(),
        order: 0,
        body,
    })
}

fn tool(title: &str, output: String) -> Box<ToolCall> {
    let mut record = ToolCall::new("call".into());
    record.title = title.into();
    record.display_output = Some(output);
    Box::new(record)
}

fn budget() -> impl Strategy<Value = usize> {
    prop_oneof![4 => 0_usize..500, 4 => 500_usize..10_000, 1 => any::<usize>()]
}

/// Builds a seed from `entries`, oldest first, offering them newest first.
fn seed(header: &str, entries: &[Entry], budget: usize) -> Option<Seed> {
    let mut builder = Seed::builder(header, budget);
    for entry in entries.iter().rev() {
        if !builder.push(entry.clone()) {
            break;
        }
    }
    builder.finish()
}

proptest! {
    /// A seed holds the newest eligible entries back to the floor or the
    /// first that did not fit, in order, within its budget.
    #[test]
    fn holds_the_newest_history_that_fits(
        rows in proptest::collection::vec((0..12_u8, "[é🦀a /]{0,30}", 0..2400_usize), 0..50),
        budget in budget(),
        header in "[é🦀a ]{0,60}",
    ) {
        let mut entries = Vec::new();
        // Each eligible entry since the latest floor, with its role.
        let mut eligible = Vec::new();
        let mut last_tool = None;
        for (index, (kind, text, size)) in rows.into_iter().enumerate() {
            let id = EntryId::from_u128(index as u128 + 1);
            let visible = !text.trim().is_empty();
            let segment = || Segment {
                text: text.clone(),
                message: String::new(),
                started_at: None,
                ended_at: None,
            };
            let (data, role) = match kind {
                0 => (EntryData::Prompt { prompt: viz_protocol::Prompt::new(text), cause: PromptCause::User }, Some("user")),
                1 => (transcript(Body::Text(segment())), Some("assistant")),
                2 => {
                    last_tool = Some(id);
                    (transcript(Body::Tool(tool("initial", "🦀".repeat(size)))), Some("tool"))
                }
                3 => (
                    EntryData::ToolUpdate {
                        entry: last_tool.unwrap_or(id),
                        record: tool("updated", "é".repeat(size)),
                    },
                    None,
                ),
                4 | 5 => {
                    let status = if kind == 4 {
                        eligible.clear();
                        CompactionStatus::Completed
                    } else {
                        CompactionStatus::InProgress
                    };
                    let role = (kind == 4).then_some("summary of everything earlier");
                    (transcript(Body::Compaction(Compaction {
                        id: String::new(),
                        status,
                        summary: text.repeat(size),
                        error: None,
                        tokens_before: None,
                        tokens_after: None,
                        started_at: 0,
                        ended_at: 0,
                    })), role.filter(|_| visible && size > 0))
                }
                6 => (EntryData::Run(RunEnd {
                    stop_reason: None,
                    error: Some(text),
                    failure: None,
                    answer: None,
                    usage: None,
                }), Some("run error")),
                7 => (transcript(Body::Thought(segment())), None),
                8 => (transcript(Body::Plan(Plan {
                    id: None,
                    at: None,
                    content: PlanContent::Markdown { text, path: None },
                })), Some("plan")),
                9 => (EntryData::TaskResult {
                    thread: ThreadId::from_u128(0),
                    text,
                    outcome: None,
                }, Some("task result")),
                10 => (EntryData::Continued, None),
                _ => (EntryData::Resumed, None),
            };
            if let Some(role) = role.filter(|role| *role == "tool" || visible) {
                eligible.push((id, role));
            }
            entries.push(Entry { reactions: Vec::new(), id, data, rev: 0, full: None });
        }

        let Some(seed) = seed(&header, &entries, budget) else {
            prop_assert!(eligible.is_empty(), "history went unrendered");
            return Ok(());
        };
        prop_assert!(seed.text.len() <= budget.min(Seed::MAX_BYTES));
        let (omitted, included) = eligible.split_at(eligible.len() - seed.included.len());
        prop_assert_eq!(&seed.included, &included.iter().map(|(id, _)| *id).collect::<Vec<_>>());
        prop_assert_eq!(seed.omitted_through, omitted.last().map(|(id, _)| *id));

        let mut remaining = seed.text.as_str();
        for (id, role) in included {
            let provenance = format!("[{role} entry={id}]\n");
            let next = remaining.split_once(&provenance);
            prop_assert!(next.is_some(), "missing or out-of-order provenance {provenance}");
            remaining = next.unwrap_or_default().1;
        }
    }

    /// Quoted history holds no slash command at a line start and cannot close
    /// the seed's block.
    #[test]
    fn quoted_history_stays_inert(text in "(/[a-z]{1,4}|</context>|[a /\n]){0,40}") {
        let entry = Entry {
            reactions: Vec::new(),
            id: EntryId::from_u128(1),
            data: EntryData::Prompt {
                prompt: viz_protocol::Prompt::new(text),
                cause: PromptCause::User,
            },
            rev: 0,
            full: None,
        };
        let mut builder = Seed::builder("New harness", usize::MAX);
        prop_assert!(builder.push(entry), "the first offered entry is always taken");
        let Some(seed) = builder.finish() else {
            return Ok(());
        };
        prop_assert_eq!(seed.text.matches("</context>").count(), 1);
        prop_assert!(seed.text.ends_with("</context>\n"));
        for line in seed.text.lines() {
            let command = line.strip_prefix('/').is_some_and(|rest| {
                rest.starts_with(|letter: char| letter.is_ascii_alphabetic())
                    && !rest.split_whitespace().next().is_some_and(|word| word.contains('/'))
            });
            prop_assert!(!command, "{line:?} reads as a command");
        }
    }

    #[test]
    fn uses_latest_tool_at_original_position(length in 700..2400_usize) {
        let original = EntryId::from_u128(1);
        let mut latest = tool("final title", format!("discarded prefix{}end", "🦀".repeat(length)));
        latest.status = ToolCallStatus::Completed;
        latest.locations.push(viz_protocol::FileTarget {
            path: "src/touched.rs".into(),
            location: viz_protocol::Location { line: None, end_line: None },
        });
        let data = [
            transcript(Body::Tool(tool("original title", String::new()))),
            EntryData::Prompt { prompt: viz_protocol::Prompt::new("after the tool"), cause: PromptCause::User },
            EntryData::ToolUpdate { entry: original, record: tool("intermediate title", String::new()) },
            EntryData::ToolUpdate { entry: original, record: latest },
        ];
        let entries: Vec<_> = data.into_iter().enumerate().map(|(index, data)| Entry {
            reactions: Vec::new(),
            id: EntryId::from_u128(index as u128 + 1), data, rev: 0, full: None,
        }).collect();

        let Some(seed) = seed("New harness", &entries, usize::MAX) else {
            return Err(TestCaseError::fail("the history went unrendered"));
        };
        prop_assert_eq!(seed.included, [original, entries[1].id]);
        prop_assert!(!seed.text.contains("original title"));
        prop_assert!(!seed.text.contains("intermediate title"));
        prop_assert!(!seed.text.contains("discarded prefix"));
        let expected = format!(
            "final title (Done)\nsrc/touched.rs\n{}end\n\n[user entry={}]",
            "🦀".repeat(511), entries[1].id,
        );
        prop_assert!(seed.text.contains(&expected));
    }
}
