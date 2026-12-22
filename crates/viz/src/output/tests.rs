use std::collections::BTreeMap;

use viz_protocol::{
    Entry, EntryData, EntryId, EntryPage, HarnessCapabilities, HarnessInfo, HarnessOption,
    HarnessProbeState, Knowledge, OptionCategory, OptionChoice, OptionKind, PlanEntry,
    PlanPriority, PlanStatus, Prompt, ThreadId, ThreadRef, TurnId, TurnOrigin, TurnOutcome,
    TurnStatus, TurnSummary,
};

use super::{Text as _, write_entry_page};

#[test]
fn plan_entries_render_as_a_checklist() {
    let step = |content: &str, status| PlanEntry {
        content: content.into(),
        priority: PlanPriority::Medium,
        status,
    };
    let plan = EntryData::Plan {
        entries: vec![
            step("read the spec", PlanStatus::Completed),
            step("write the code", PlanStatus::InProgress),
            step("ship it", PlanStatus::Pending),
        ],
    };
    let mut out = Vec::new();
    plan.write_text(&mut out).expect("render plan");
    assert_eq!(
        String::from_utf8(out).expect("UTF-8"),
        "[plan]\n  [x] read the spec\n  [~] write the code\n  [ ] ship it\n"
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one fixture renders the complete harness catalog shape"
)]
fn harness_info_renders_state_models_thinking_and_custom_options() {
    let choice = |value: &str, name: &str| OptionChoice {
        value: value.into(),
        name: name.into(),
        description: None,
        group: None,
    };
    let mut model_thinking = BTreeMap::new();
    model_thinking.insert("echo".to_owned(), Knowledge::Unsupported);
    model_thinking.insert(
        "deep".to_owned(),
        Knowledge::Known(vec![choice("low", "Low"), choice("high", "High")]),
    );
    let harness = HarnessInfo {
        id: "echo".into(),
        name: "Echo".into(),
        default: true,
        options: vec![
            HarnessOption {
                id: "model".into(),
                name: "Model".into(),
                description: None,
                category: Some(OptionCategory::Model),
                kind: OptionKind::Select {
                    value: "echo".into(),
                    choices: vec![choice("echo", "Echo"), choice("deep", "Deep")],
                },
            },
            HarnessOption {
                id: "mode".into(),
                name: "Access".into(),
                description: None,
                category: Some(OptionCategory::Mode),
                kind: OptionKind::Select {
                    value: "full-access".into(),
                    choices: vec![choice("full-access", "Full access")],
                },
            },
            HarnessOption {
                id: "speed".into(),
                name: "Speed".into(),
                description: None,
                category: None,
                kind: OptionKind::Select {
                    value: "standard".into(),
                    choices: vec![choice("standard", "Standard"), choice("fast", "Fast")],
                },
            },
            HarnessOption {
                id: "verbose".into(),
                name: "Verbose".into(),
                description: None,
                category: None,
                kind: OptionKind::Boolean { value: false },
            },
        ],
        commands: Vec::new(),
        probe_state: HarnessProbeState::NeedsAuth {
            message: "sign in first".into(),
        },
        capabilities: HarnessCapabilities::default(),
        model_thinking,
    };
    let mut out = Vec::new();
    harness.write_text(&mut out).expect("render harness");
    let text = String::from_utf8(out).expect("UTF-8");
    assert!(text.contains("echo             Echo (default)"), "{text}");
    assert!(text.contains("state: needs_auth: sign in first"), "{text}");
    assert!(
        text.contains("echo (Echo) (default)  thinking: unsupported"),
        "{text}"
    );
    assert!(
        text.contains("deep (Deep)  thinking: low (Low), high (High)"),
        "{text}"
    );
    assert!(text.contains("speed Speed: standard"), "{text}");
    assert!(text.contains("fast (Fast)"), "{text}");
    assert!(text.contains("verbose Verbose: false (boolean)"), "{text}");
    assert!(!text.contains("mode Access"), "{text}");
}

#[test]
fn harness_model_option_prefers_category_over_fallback_id() {
    let choice = |value: &str| OptionChoice {
        value: value.into(),
        name: value.into(),
        description: None,
        group: None,
    };
    let harness = HarnessInfo {
        id: "echo".into(),
        name: "Echo".into(),
        default: true,
        options: vec![
            HarnessOption {
                id: "model".into(),
                name: "Fallback Model".into(),
                description: None,
                category: None,
                kind: OptionKind::Select {
                    value: "fallback".into(),
                    choices: vec![choice("fallback")],
                },
            },
            HarnessOption {
                id: "canonical".into(),
                name: "Canonical Model".into(),
                description: None,
                category: Some(OptionCategory::Model),
                kind: OptionKind::Select {
                    value: "canonical".into(),
                    choices: vec![choice("canonical")],
                },
            },
        ],
        commands: Vec::new(),
        probe_state: HarnessProbeState::Ready,
        capabilities: HarnessCapabilities::default(),
        model_thinking: BTreeMap::new(),
    };
    let mut out = Vec::new();
    harness.write_text(&mut out).expect("render harness");
    let text = String::from_utf8(out).expect("UTF-8");
    assert!(text.contains("canonical (default)"), "{text}");
    assert!(!text.contains("fallback"), "{text}");
}

#[test]
fn entry_page_renders_entryless_terminal_turns_in_chronological_order() {
    let thread_id = ThreadId::new();
    let turn = |seq: i64, status: TurnStatus, prompt: &str, error: Option<&str>| TurnSummary {
        id: TurnId::new(),
        thread_id: thread_id.clone(),
        seq,
        status,
        prompt: Prompt {
            text: prompt.into(),
            attachments: Vec::new(),
        },
        origin: TurnOrigin::User,
        error: error.map(str::to_owned),
        usage: None,
        created_at: 1_000 + seq,
        ended_at: status.is_terminal().then_some(2_000 + seq),
    };
    let entry = |seq: i64, turn: &TurnSummary, text: &str| Entry {
        seq,
        id: EntryId::new(),
        thread_id: thread_id.clone(),
        turn_id: Some(turn.id.clone()),
        data: EntryData::Text { text: text.into() },
        created_at: 1_000 + seq,
    };
    let first = turn(1, TurnStatus::Completed, "one", None);
    let failed = turn(2, TurnStatus::Failed, "failed prompt", Some("boom"));
    let interrupted = turn(3, TurnStatus::Interrupted, "interrupted prompt", None);
    let last = turn(4, TurnStatus::Completed, "four", None);
    let empty_completed = turn(5, TurnStatus::Completed, "empty", None);
    let entries = vec![
        entry(1, &first, "answer one"),
        entry(2, &last, "answer four"),
    ];
    let page = EntryPage {
        entries,
        turns: vec![last, first, failed, interrupted, empty_completed],
        has_more: false,
    };
    let mut out = Vec::new();
    write_entry_page(&page, &mut out).expect("render page");
    let text = String::from_utf8(out).expect("UTF-8");
    assert_eq!(
        text,
        "answer one\n> failed prompt\n[failed] boom\n> interrupted prompt\n[interrupted]\nanswer four\n"
    );
}

#[test]
fn entry_page_reports_terminal_status_even_when_entries_exist() {
    let thread_id = ThreadId::new();
    let turn_id = TurnId::new();
    let summary = TurnSummary {
        id: turn_id.clone(),
        thread_id: thread_id.clone(),
        seq: 1,
        status: TurnStatus::Failed,
        prompt: Prompt {
            text: "failed prompt".into(),
            attachments: Vec::new(),
        },
        origin: TurnOrigin::User,
        error: Some("tool exploded".into()),
        usage: None,
        created_at: 1,
        ended_at: Some(2),
    };
    let entries = vec![
        Entry {
            seq: 1,
            id: EntryId::new(),
            thread_id: thread_id.clone(),
            turn_id: Some(turn_id.clone()),
            data: EntryData::Prompt {
                text: "failed prompt".into(),
                attachments: Vec::new(),
                origin: TurnOrigin::User,
            },
            created_at: 1,
        },
        Entry {
            seq: 2,
            id: EntryId::new(),
            thread_id,
            turn_id: Some(turn_id),
            data: EntryData::Text {
                text: "partial answer".into(),
            },
            created_at: 2,
        },
    ];
    let page = EntryPage {
        entries,
        turns: vec![summary],
        has_more: false,
    };
    let mut out = Vec::new();
    write_entry_page(&page, &mut out).expect("render page");
    let text = String::from_utf8(out).expect("UTF-8");
    assert_eq!(
        text,
        "> failed prompt\npartial answer\n[failed] tool exploded\n"
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one fixture renders a turn split by a turnless task result entry"
)]
fn entry_page_prints_terminal_marker_once_after_split_turns_last_group() {
    let thread_id = ThreadId::new();
    let turn_id = TurnId::new();
    let summary = TurnSummary {
        id: turn_id.clone(),
        thread_id: thread_id.clone(),
        seq: 1,
        status: TurnStatus::Failed,
        prompt: Prompt {
            text: "failed prompt".into(),
            attachments: Vec::new(),
        },
        origin: TurnOrigin::User,
        error: Some("boom".into()),
        usage: None,
        created_at: 1,
        ended_at: Some(2),
    };
    let entries = vec![
        Entry {
            seq: 1,
            id: EntryId::new(),
            thread_id: thread_id.clone(),
            turn_id: Some(turn_id.clone()),
            data: EntryData::Prompt {
                text: "failed prompt".into(),
                attachments: Vec::new(),
                origin: TurnOrigin::User,
            },
            created_at: 1,
        },
        Entry {
            seq: 2,
            id: EntryId::new(),
            thread_id: thread_id.clone(),
            turn_id: None,
            data: EntryData::TaskResult {
                child: ThreadRef {
                    env: "local".into(),
                    thread_id: ThreadId::new(),
                },
                title: "child".into(),
                status: TurnOutcome::Completed,
                summary: "done".into(),
            },
            created_at: 2,
        },
        Entry {
            seq: 3,
            id: EntryId::new(),
            thread_id,
            turn_id: Some(turn_id),
            data: EntryData::Text {
                text: "partial answer".into(),
            },
            created_at: 3,
        },
    ];
    let page = EntryPage {
        entries,
        turns: vec![summary],
        has_more: false,
    };
    let mut out = Vec::new();
    write_entry_page(&page, &mut out).expect("render page");
    let text = String::from_utf8(out).expect("UTF-8");
    assert_eq!(
        text,
        "> failed prompt\n[subagent child completed] done\npartial answer\n[failed] boom\n"
    );
    assert_eq!(
        text.matches("[failed]").count(),
        1,
        "failure marker prints once after the turn's last group"
    );
}
