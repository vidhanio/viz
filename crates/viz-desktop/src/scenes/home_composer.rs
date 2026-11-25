//! Preview scenes for centered Home hero states, Project
//! Picker, Home context strip, inline `Mark::Pill` chips, two-row attachment
//! strip, tucked `@`/`/`/`$`/`#` completion drawers, and active-run Steer/Queue
//! CTA + dashed queued deck.

use viz_client::protocol::{
    Access, AccessKind, AccessMode, AccessSource, CommandSource, ConfigOption, DependentChoice,
    DependentOption, Environment, EnvironmentStatus, FileSearchKind, FileSearchMatch, GitHubItem,
    GitHubItemKind, GitHubPull, GitHubPullState, Harness, HarnessStatus, OptionChoice, OptionKind,
    OptionValue, Project, ProjectSettings, QueuedInput, RunId, SlashCommand, Task, TaskId,
    TaskStatus, ThreadId, ThreadStatus, WorktreeTarget,
};

use super::{
    data::{THREAD, options},
    fixtures::{seed_checkouts, seed_workspace},
};
use crate::{
    app::Desktop,
    model::{AttachmentStatus, DraftAttachment, NewThread},
    update::HOME_PROJECT_PICKER,
};

/// Tiny 8×8 RGB PNG for deterministic attachment thumbnail previews.
const SAMPLE_PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00, 0x08, 0x08, 0x02, 0x00, 0x00, 0x00, 0x4b, 0x6d, 0x29,
    0xdc, 0x00, 0x00, 0x00, 0x9e, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x0d, 0xc9, 0xa1, 0x0d, 0x04,
    0x20, 0x0c, 0x00, 0xc0, 0xdf, 0xe5, 0xc7, 0x40, 0x75, 0x86, 0x86, 0x21, 0x1a, 0x66, 0x40, 0x75,
    0x82, 0x26, 0x75, 0x04, 0x09, 0x16, 0x81, 0x29, 0x12, 0x5b, 0x82, 0xfa, 0x85, 0x9e, 0xb3, 0xf7,
    0xf9, 0x82, 0x06, 0xa8, 0x08, 0x3d, 0xc1, 0x60, 0xb0, 0x02, 0x7b, 0x82, 0x1f, 0xf8, 0x7d, 0xbe,
    0x51, 0x43, 0xac, 0x18, 0x7b, 0x8a, 0x83, 0xa3, 0x95, 0xb8, 0x67, 0xf4, 0x13, 0x5f, 0x90, 0x06,
    0xaa, 0x48, 0x3d, 0xd1, 0x60, 0xb2, 0x42, 0x7b, 0x92, 0x1f, 0x7a, 0x91, 0x35, 0xe4, 0x8a, 0xb9,
    0xa7, 0x3c, 0x38, 0x5b, 0xc9, 0x7b, 0x66, 0x3f, 0xf9, 0x85, 0x68, 0x90, 0x8a, 0xd2, 0x93, 0x0c,
    0x16, 0x2b, 0xb2, 0xa7, 0xf8, 0x91, 0x17, 0x4d, 0x43, 0xab, 0xd8, 0x7a, 0x6a, 0x83, 0x9b, 0x95,
    0xb6, 0x67, 0xf3, 0xd3, 0x5e, 0x2c, 0x0d, 0xab, 0xe2, 0xea, 0x69, 0x0d, 0x5e, 0x56, 0xd6, 0x9e,
    0xcb, 0xcf, 0x7a, 0x71, 0x35, 0xdc, 0x8a, 0xb7, 0xa7, 0x3b, 0xf8, 0x5a, 0xb9, 0x7b, 0x5e, 0x3f,
    0xf7, 0xf7, 0x07, 0x37, 0x41, 0x6c, 0x61, 0x62, 0x7b, 0xe8, 0x08, 0x00, 0x00, 0x00, 0x00, 0x49,
    0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];

fn preview_access_modes() -> Vec<AccessMode> {
    vec![
        AccessMode {
            kind: AccessKind::Ask,
            label: "Supervised".into(),
            native: None,
        },
        AccessMode {
            kind: AccessKind::AcceptEdits,
            label: "Auto-accept edits".into(),
            native: None,
        },
        AccessMode {
            kind: AccessKind::Full,
            label: "Full access".into(),
            native: None,
        },
        AccessMode {
            kind: AccessKind::ReadOnly,
            label: "Plan / Read-only".into(),
            native: None,
        },
    ]
}

fn seed_home_harnesses(s: &mut Desktop) {
    s.model.cache_mut().harnesses = vec![Harness {
        id: "claude".into(),
        name: "Claude Code".into(),
        default: true,
        icon: "claude".into(),
        status: HarnessStatus::Ready,
        checked_at: None,
        options: options(),
        access: preview_access_modes(),
        commands: vec![
            SlashCommand {
                name: "review".into(),
                description: "Review unstaged changes in the working tree".into(),
                hint: Some("[path]".into()),
                source: CommandSource::Command,
            },
            SlashCommand {
                name: "rust-best-practices".into(),
                description: "Repo idioms and strict clippy checklist".into(),
                hint: None,
                source: CommandSource::Skill,
            },
        ],
    }];
}

/// Home State A: No project selected, centered hero + composer + `"Full
/// access"`.
pub(super) fn home_no_project(s: &mut Desktop) {
    seed_workspace(&mut s.model);
    seed_home_harnesses(s);
    s.model.selection.selected = None;
    s.model.selection.new_thread = Some(NewThread::new(1, None));
    s.model.composer.draft_focused = false;
    s.sync_widgets_from_model();
}

/// Home State A with the searchable `288px` Project Picker combobox open.
pub(super) fn home_project_menu(s: &mut Desktop) {
    home_no_project(s);
    if let Some(project) = s.model.cache_mut().project_mut("/work/workbench") {
        project.settings.pinned = true;
    }
    s.model.cache_mut().push_project(Project {
        id: viz_client::protocol::ProjectId::from_u128(3),
        settings: ProjectSettings::default(),
        name: "Release scripts".into(),
        path: "/work/release-scripts".into(),
        created_at: 0,
        git: false,
        branch: None,
    });
    s.model.composer.open_picker = Some(HOME_PROJECT_PICKER.into());
    s.sync_widgets_from_model();
}

/// Home State B: Project selected (`"What should we build in Workbench?"`)
/// with the bottom Context Strip showing Environment, Worktree mode, Branch,
/// and Access Mode.
pub(super) fn home_project(s: &mut Desktop) {
    seed_workspace(&mut s.model);
    seed_home_harnesses(s);
    seed_checkouts(&mut s.model);
    s.model.connection.environments = vec![
        Environment {
            id: "local".into(),
            url: None,
            status: EnvironmentStatus::Local,
        },
        Environment {
            id: "build-box".into(),
            url: Some("https://build-box.tailnet.ts.net".into()),
            status: EnvironmentStatus::Reachable,
        },
    ];
    let project = s.model.cache().project("/work/workbench").cloned();
    let mut draft = NewThread::new(2, project.as_ref());
    draft.worktree = Some(WorktreeTarget::New {
        base: Some("main".into()),
        branch: None,
    });
    s.model.selection.selected = None;
    s.model.selection.new_thread = Some(draft);
    s.model.composer.draft_focused = true;
    s.sync_widgets_from_model();
}

/// Home State C: Zero projects configured on first launch.
pub(super) fn home_empty(s: &mut Desktop) {
    seed_workspace(&mut s.model);
    seed_home_harnesses(s);
    let cache = s.model.cache_mut();
    cache.clear_projects();
    cache.clear_threads();
    cache.clear_open_thread();
    s.model.selection.selected = None;
    s.model.selection.new_thread = None;
    s.sync_widgets_from_model();
}

/// Active thread composer showcasing inline atomic `@file`, `$skill`, and `#pr`
/// `Mark::Pill` chips plus Row A `64×64` media thumbnails and Row B `28px` file
/// attachment rows.
pub(super) fn composer_chips(s: &mut Desktop) {
    seed_workspace(&mut s.model);
    let pr = GitHubItem {
        kind: GitHubItemKind::PullRequest,
        number: 142,
        title: "Preserve final newline in markdown export".into(),
        url: "https://github.com/acme/workbench/pull/142".into(),
        state: "open".into(),
    };
    s.model.composer.draft = crate::composer::codec::decode(&viz_client::protocol::Prompt {
        text: "Inspect [@markdown.rs](ref:0) using [^Claude Opus 4.7 · High](ref:1) from [&Preserve final newline](ref:2) with [$rust-review](ref:3) for [#142](ref:4).".into(),
        refs: vec![
            viz_client::protocol::PromptRef::File { path: "src/export/markdown.rs".into(), directory: false },
            viz_client::protocol::PromptRef::Model {
                harness: Some("claude".into()),
                model: "claude-opus-4-7".into(),
                thinking: Some("high".into()),
            },
            viz_client::protocol::PromptRef::Thread { thread: THREAD },
            viz_client::protocol::PromptRef::Skill { name: "rust-review".into() },
            viz_client::protocol::PromptRef::GitHub { item: pr },
        ],
    });
    s.model.composer.draft.attachments = vec![
        DraftAttachment {
            id: crate::composer::codec::RefId::new(),
            name: "timeline-before.png".into(),
            mime: "image/png".into(),
            bytes: bytes::Bytes::from_static(SAMPLE_PNG),
        },
        DraftAttachment {
            id: crate::composer::codec::RefId::new(),
            name: "composer-mock.png".into(),
            mime: "image/png".into(),
            bytes: bytes::Bytes::from_static(SAMPLE_PNG),
        },
        DraftAttachment {
            id: crate::composer::codec::RefId::new(),
            name: "export-trace.log".into(),
            mime: "text/plain".into(),
            bytes: "line 1\nline 2\nexport ok\n"
                .repeat(120)
                .into_bytes()
                .into(),
        },
        DraftAttachment {
            id: crate::composer::codec::RefId::new(),
            name: "schema.json".into(),
            mime: "application/json".into(),
            bytes: "{\"version\":2,\"methods\":[]}\n"
                .repeat(45)
                .into_bytes()
                .into(),
        },
    ];
    let draft = &mut s.model.composer.draft;
    let refs = draft
        .attachments
        .iter()
        .map(DraftAttachment::pill)
        .collect::<Vec<_>>();
    crate::composer::codec::append(draft, refs);

    s.model.composer.draft.attachment_statuses = vec![
        AttachmentStatus::Ready,
        AttachmentStatus::Uploading(Some(68)),
        AttachmentStatus::Ready,
        AttachmentStatus::Ready,
    ];
    s.model.composer.draft_focused = true;
    s.sync_widgets_from_model();
}

/// Tucked `@` mention drawer with ranked files (character highlights + folder)
/// and recent threads.
pub(super) fn composer_at(s: &mut Desktop) {
    seed_workspace(&mut s.model);
    s.model.composer.draft.text = "@exp".into();
    s.model.composer.draft_focused = true;
    s.model.composer.completion.preview_files(
        "exp",
        vec![
            FileSearchMatch {
                path: "src/export/markdown.rs".into(),
                kind: FileSearchKind::File,
                score: 120,
                positions: vec![4, 5, 6],
            },
            FileSearchMatch {
                path: "src/export".into(),
                kind: FileSearchKind::Directory,
                score: 110,
                positions: vec![4, 5, 6],
            },
            FileSearchMatch {
                path: "crates/workbench/src/export/line_ending.rs".into(),
                kind: FileSearchKind::File,
                score: 95,
                positions: vec![21, 22, 23],
            },
        ],
        0,
    );
    s.sync_widgets_from_model();
}

/// Tucked `/` slash-command drawer with built-ins (`/model`, `/clear`,
/// `/compact`) and ACP harness commands.
pub(super) fn composer_slash(s: &mut Desktop) {
    seed_workspace(&mut s.model);
    if let Some(state) = s.model.cache_mut().open_thread_mut(THREAD).state.as_mut() {
        state.commands = vec![
            SlashCommand {
                name: "review".into(),
                description: "Review unstaged changes in the working tree".into(),
                hint: Some("[path]".into()),
                source: CommandSource::Command,
            },
            SlashCommand {
                name: "plan".into(),
                description: "Draft a step-by-step plan before making edits".into(),
                hint: None,
                source: CommandSource::Command,
            },
            SlashCommand {
                name: "design".into(),
                description: "Generate a UI design review from a brief".into(),
                hint: None,
                source: CommandSource::Skill,
            },
        ];
    }
    s.model.composer.draft.text = "/".into();
    s.model.composer.draft_focused = true;
    s.model.composer.completion.preview_slash("", 0);
    s.sync_widgets_from_model();
}

/// Tucked `$` skill drawer showing provider/repo skills with
/// `SkillSourceBadge`.
pub(super) fn composer_dollar(s: &mut Desktop) {
    seed_workspace(&mut s.model);
    if let Some(state) = s.model.cache_mut().open_thread_mut(THREAD).state.as_mut() {
        state.commands = vec![
            SlashCommand {
                name: "rust-best-practices".into(),
                description: "Repo idioms, clippy hygiene, and error modeling".into(),
                hint: None,
                source: CommandSource::Skill,
            },
            SlashCommand {
                name: "ui-audit".into(),
                description: "Project visual layout and contrast review".into(),
                hint: None,
                source: CommandSource::Skill,
            },
            SlashCommand {
                name: "git-release".into(),
                description: "Personal changelog and tag checklist".into(),
                hint: None,
                source: CommandSource::Skill,
            },
        ];
    }
    s.model.composer.draft.text = "$".into();
    s.model.composer.draft_focused = true;
    s.model.composer.completion.preview_skills("", 0);
    s.sync_widgets_from_model();
}

/// Tucked `#` pull-request and issue mention drawer showing linked PR first
/// followed by repo PRs and issues.
pub(super) fn composer_hash(s: &mut Desktop) {
    seed_workspace(&mut s.model);
    if let Some(summary) = s.model.cache_mut().summary_mut(THREAD) {
        summary.pull_request = Some(GitHubPull {
            number: 142,
            title: "Preserve final newline in markdown export".into(),
            url: "https://github.com/acme/workbench/pull/142".into(),
            state: GitHubPullState::Open,
            draft: false,
            head: "fix/final-newline".into(),
            head_commit: "abc1234".into(),
            base: "main".into(),
            additions: 24,
            deletions: 6,
            mergeable: "mergeable".into(),
            checks: Some("passing".into()),
            review: Some("approved".into()),
        });
    }
    s.model.composer.draft.text = "#".into();
    s.model.composer.draft_focused = true;
    s.model.composer.completion.preview_github(
        "",
        vec![
            GitHubItem {
                kind: GitHubItemKind::PullRequest,
                number: 139,
                title: "Add CRLF line-ending preservation for Windows exports".into(),
                url: "https://github.com/acme/workbench/pull/139".into(),
                state: "draft".into(),
            },
            GitHubItem {
                kind: GitHubItemKind::PullRequest,
                number: 131,
                title: "Refactor markdown block joiner".into(),
                url: "https://github.com/acme/workbench/pull/131".into(),
                state: "merged".into(),
            },
            GitHubItem {
                kind: GitHubItemKind::Issue,
                number: 128,
                title: "Export strips trailing newline when last block is fenced code".into(),
                url: "https://github.com/acme/workbench/issues/128".into(),
                state: "open".into(),
            },
        ],
        0,
    );
    s.sync_widgets_from_model();
}

/// Active running thread with Steer/Queue/Stop CTA, non-default Access Mode
/// chip, and right-aligned dashed `QueuedRunsControl` stack.
pub(super) fn composer_queued(s: &mut Desktop) {
    seed_workspace(&mut s.model);
    if let Some(state) = s.model.cache_mut().open_thread_mut(THREAD).state.as_mut() {
        state.status = ThreadStatus::Working;
        state.access = Access {
            current: AccessMode {
                kind: AccessKind::AcceptEdits,
                label: "Auto-accept edits".into(),
                native: None,
            },
            source: AccessSource::Thread,
            modes: preview_access_modes(),
        };
        state.queue = vec![
            QueuedInput {
                run: RunId::from_u128(501),
                prompt: viz_client::protocol::Prompt::new("Also check whether fenced code blocks preserve CRLF endings."),
            },
            QueuedInput {
                run: RunId::from_u128(502),
                prompt: viz_client::protocol::Prompt {
                    text: "Update the CLI flag help text once the exporter passes. [export.log](ref:0)".into(),
                    refs: vec![viz_client::protocol::PromptRef::Attachment { id: "export.log".into(), name: "export.log".into(), mime: "text/plain".into() }],
                },
            },
        ];
    }
    s.model.composer.draft.text = "Focus on src/export/markdown.rs first.".into();
    s.model.composer.draft_focused = true;
    s.sync_widgets_from_model();
}

/// Active thread composer showcasing live WYSIWYG-style Markdown decorations:
/// heading, bold, italic, strikethrough, inline code, link, blockquote, lists,
/// task items, and language-highlighted fenced code block.
pub(super) fn composer_markdown(s: &mut Desktop) {
    seed_workspace(&mut s.model);
    let text = "\
## Ship live Markdown
Use **bold**, *italic*, ~~legacy toolbar~~, `inline_code()`, and [docs](https://example.com).
> Quoted note with **emphasis** and `tokens`
- [x] Remove formatting buttons
- [ ] Highlight fenced blocks
```rust
fn greet(name: &str) -> String {
    format!(\"hello {name}\")
}
```";
    s.model.composer.draft.text = text.into();
    s.model.composer.draft_focused = true;
    s.sync_widgets_from_model();
}

/// `^` model & thinking-level completion popup spanning multiple configured
/// harnesses with interactive thinking-level chips on the highlighted row.
pub(super) fn composer_caret(s: &mut Desktop) {
    seed_workspace(&mut s.model);
    let make_levels = |vals: &[&str], def: &str| DependentOption {
        id: "effort".into(),
        name: "Effort".into(),
        description: None,
        value: OptionValue::Select(def.into()),
        choices: vals
            .iter()
            .map(|v| DependentChoice {
                value: (*v).into(),
                name: (*v).into(),
                description: None,
            })
            .collect(),
    };
    let make_model_opt = |current: &str, items: &[(&str, &str, &[&str], &str)]| ConfigOption {
        id: "model".into(),
        name: "Model".into(),
        description: None,
        category: Some("model".into()),
        kind: OptionKind::Select,
        value: OptionValue::Select(current.into()),
        choices: items
            .iter()
            .map(|(val, name, lvls, def)| OptionChoice {
                value: (*val).into(),
                name: (*name).into(),
                description: None,
                group: None,
                thinking: (!lvls.is_empty()).then(|| make_levels(lvls, def)),
            })
            .collect(),
    };

    s.model.cache_mut().harnesses = vec![
        Harness {
            id: "claude".into(),
            name: "Claude Code".into(),
            default: true,
            icon: "claude".into(),
            status: HarnessStatus::Ready,
            checked_at: None,
            options: vec![make_model_opt(
                "claude-opus-4-7",
                &[
                    (
                        "claude-opus-4-7",
                        "Claude Opus 4.7",
                        &["low", "medium", "high", "max"],
                        "high",
                    ),
                    (
                        "claude-sonnet-4-6",
                        "Claude Sonnet 4.6",
                        &["low", "medium", "high"],
                        "medium",
                    ),
                    ("claude-haiku-4-5", "Claude Haiku 4.5", &[], ""),
                ],
            )],
            access: preview_access_modes(),
            commands: Vec::new(),
        },
        Harness {
            id: "codex".into(),
            name: "Codex".into(),
            default: false,
            icon: "codex".into(),
            status: HarnessStatus::Ready,
            checked_at: None,
            options: vec![make_model_opt(
                "gpt-5.4",
                &[
                    (
                        "gpt-5.4",
                        "GPT-5.4",
                        &["low", "medium", "high", "xhigh"],
                        "high",
                    ),
                    ("gpt-5.4-mini", "GPT-5.4 Mini", &["low", "medium"], "medium"),
                ],
            )],
            access: preview_access_modes(),
            commands: Vec::new(),
        },
    ];
    let claude_options = s.model.harnesses()[0].options.clone();
    if let Some(state) = s.model.cache_mut().open_thread_mut(THREAD).state.as_mut() {
        state.harness = "claude".into();
        state.options = claude_options;
    }
    s.model.composer.draft.text = "^".into();
    s.model.composer.draft_focused = true;
    s.sync_widgets_from_model();
    s.model.composer.completion.preview_models("", 0, Some(2));
}

/// `&` thread and delegated task completion popup showing threads with status
/// dots and delegated tasks with lifecycle badges.
pub(super) fn composer_amp(s: &mut Desktop) {
    seed_workspace(&mut s.model);
    let now = super::timeline::BASE_TS + 3_600_000;
    s.model.disclosure.tool_clock = now;
    s.model.cache_mut().tasks = vec![
        Task {
            id: TaskId::from_u128(0x0195_a8c0_6b1e_7c42_9a3d_5f0e_8b7c_1d2a),
            parent: THREAD,
            environment: "local".into(),
            thread: Some(ThreadId::from_u128(10)),
            run: None,
            title: "Verify CRLF export across Windows fixtures".into(),
            status: TaskStatus::Running,
            reachable: true,
            result: None,
            error: None,
        },
        Task {
            id: TaskId::from_u128(0x0195_a8c0_9911_7c42_9a3d_5f0e_8b7c_1d2b),
            parent: THREAD,
            environment: "build-box".into(),
            thread: Some(ThreadId::from_u128(11)),
            run: None,
            title: "Build release tarballs on Linux runner".into(),
            status: TaskStatus::Completed,
            reachable: true,
            result: Some("Built 2 tarballs cleanly.".into()),
            error: None,
        },
    ];
    s.model.composer.draft.text = "Continue from &".into();
    s.model.composer.draft_focused = true;
    s.model.composer.completion.preview_threads("", 0);
    s.sync_widgets_from_model();
}
