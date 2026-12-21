//! Shared action vocabulary, registry completeness, slash aliases, and
//! availability checks.

use std::collections::HashSet;

use viz_app::{
    actions::{ACTIONS, Action, ActionCategory, ActionContext, by_slash},
    commands::LOCAL_COMMANDS,
};

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one assertion table verifies every action spec and category"
)]
fn every_action_has_one_spec_and_all_categories_are_covered() {
    let all = [
        Action::NewThread,
        Action::SubmitPrompt,
        Action::FocusSidebar,
        Action::FocusTimeline,
        Action::FocusComposer,
        Action::EditInEditor,
        Action::Quit,
        Action::StopTurn,
        Action::Interrupt,
        Action::LoadOlder,
        Action::ToggleExpanded,
        Action::RenameThread,
        Action::ArchiveThread,
        Action::UnarchiveThread,
        Action::ToggleUnread,
        Action::DeleteThread,
        Action::ForkThread,
        Action::AnswerQuestion,
        Action::DeclineQuestion,
        Action::CloseTab,
        Action::CloseOtherTabs,
        Action::NextTab,
        Action::PrevTab,
        Action::ToggleSidebar,
        Action::ToggleContextPanel,
        Action::OpenModelPicker,
        Action::OpenThinkingPicker,
        Action::OpenHarnessPicker,
        Action::OpenOptionsPicker,
        Action::RefreshCatalog,
        Action::OpenWorktreePicker,
        Action::OpenUsage,
        Action::SearchThreads,
        Action::AttachFile,
        Action::DetachFile,
        Action::OpenCommandPalette,
        Action::OpenHelp,
        Action::OpenKeybindings,
    ];
    let ids: HashSet<Action> = ACTIONS.iter().map(|spec| spec.action).collect();
    assert_eq!(ids.len(), ACTIONS.len());
    assert_eq!(ids.len(), all.len());
    for action in all {
        assert_eq!(action.spec().action, action);
        assert_ne!(action.spec().title, "");
        assert_ne!(action.spec().description, "");
    }
    let categories: HashSet<ActionCategory> = ACTIONS.iter().map(|spec| spec.category).collect();
    for category in [
        ActionCategory::Workspace,
        ActionCategory::Thread,
        ActionCategory::Tab,
        ActionCategory::Panel,
        ActionCategory::Picker,
        ActionCategory::Palette,
        ActionCategory::Help,
    ] {
        assert!(categories.contains(&category), "missing {category:?}");
        assert_ne!(category.title(), "");
    }
}

#[test]
fn slash_aliases_are_exactly_the_five_local_commands() {
    let slash_aliases: Vec<&str> = ACTIONS.iter().filter_map(|spec| spec.slash).collect();
    let local: Vec<String> = LOCAL_COMMANDS
        .iter()
        .map(|spec| format!("/{}", spec.slash))
        .collect();
    assert_eq!(slash_aliases, local);
    for spec in LOCAL_COMMANDS {
        let action = Action::for_slash(spec.slash).expect("action");
        assert_eq!(
            action
                .spec()
                .slash
                .expect("action slash")
                .trim_start_matches('/'),
            spec.slash
        );
        assert!(by_slash(&format!("/{}", spec.slash)).is_some());
        let action = Action::for_slash(spec.slash).expect("action");
        assert!(action.spec().named(spec.slash));
    }
    assert!(by_slash("stop").is_none());
}

#[test]
fn availability_reflects_thread_tab_question_and_attachment_context() {
    let idle = ActionContext::default();
    assert!(Action::NewThread.spec().is_available(&idle));
    assert!(Action::OpenCommandPalette.spec().is_available(&idle));
    assert!(!Action::StopTurn.spec().is_available(&idle));
    assert!(!Action::RenameThread.spec().is_available(&idle));
    assert!(!Action::AnswerQuestion.spec().is_available(&idle));
    assert!(!Action::CloseTab.spec().is_available(&idle));
    assert!(!Action::NextTab.spec().is_available(&idle));
    assert!(!Action::DetachFile.spec().is_available(&idle));

    let working = ActionContext {
        has_thread: true,
        thread_working: true,
        has_tabs: true,
        has_active_tab: true,
        ..ActionContext::default()
    };
    assert!(Action::StopTurn.spec().is_available(&working));
    assert!(Action::RenameThread.spec().is_available(&working));
    assert!(Action::ArchiveThread.spec().is_available(&working));
    assert!(!Action::UnarchiveThread.spec().is_available(&working));
    assert!(!Action::AnswerQuestion.spec().is_available(&working));
    assert!(Action::CloseTab.spec().is_available(&working));
    assert!(Action::NextTab.spec().is_available(&working));
    assert!(!Action::CloseOtherTabs.spec().is_available(&working));

    let question = ActionContext {
        has_thread: true,
        has_question: true,
        thread_archived: true,
        has_attachments: true,
        has_tabs: true,
        has_active_tab: true,
        multiple_tabs: true,
        ..ActionContext::default()
    };
    assert!(Action::AnswerQuestion.spec().is_available(&question));
    assert!(Action::DeclineQuestion.spec().is_available(&question));
    assert!(Action::UnarchiveThread.spec().is_available(&question));
    assert!(!Action::ArchiveThread.spec().is_available(&question));
    assert!(Action::DetachFile.spec().is_available(&question));
    assert!(Action::CloseOtherTabs.spec().is_available(&question));
}

#[test]
fn action_vocabulary_excludes_queue_bot_file_reminder_and_thread_move_actions() {
    let forbidden = [
        "queue",
        "cancel queued",
        "bot file",
        "reminder",
        "thread move",
        "move thread",
    ];
    for spec in ACTIONS {
        let text = format!("{:?} {} {}", spec.action, spec.title, spec.description).to_lowercase();
        for needle in forbidden {
            assert!(
                !text.contains(needle),
                "action {:?} contains forbidden concept {needle:?}",
                spec.action
            );
        }
    }
}
