//! Preview scenes for menus, palette, dialogs, drafts, completions,
//! environments, and empty/offline states.

use viz_client::protocol::{
    EntryId, Environment, EnvironmentStatus, Harness, Project, SearchHit, ThreadId, WorktreeTarget,
};

use super::{
    data::{THREAD, option, options, transcript},
    fixtures::{seed_checkouts, seed_workspace, select_preview},
};
use crate::{
    app::Desktop,
    checkout,
    model::{
        ContextMenu, ContextSubmenu, DraftAttachment, NewThread, PaletteSearch, ProjectFilter,
        SidebarEdit, Status, Transcript,
    },
};

pub(super) fn new_agent(s: &mut Desktop) {
    seed_workspace(&mut s.model);
    let draft = NewThread::new(s.model.project());
    s.model.selection.target = crate::model::state::ActiveTarget::Draft(Box::new(draft));
    s.model.cache_mut().harnesses = vec![
        Harness {
            icon: viz_client::protocol::HarnessIcon::Omp,
            status: viz_client::protocol::HarnessStatus::Ready,
            checked_at: None,
            access: Vec::new(),
            commands: Vec::new(),
            id: "omp".into(),
            name: "Oh My Pi".into(),
            default: false,
            options: options(),
        },
        Harness {
            icon: viz_client::protocol::HarnessIcon::Codex,
            status: viz_client::protocol::HarnessStatus::Ready,
            checked_at: None,
            access: Vec::new(),
            commands: Vec::new(),
            id: "codex".into(),
            name: "Codex".into(),
            default: false,
            options: Vec::new(),
        },
        Harness {
            icon: viz_client::protocol::HarnessIcon::Gemini,
            status: viz_client::protocol::HarnessStatus::Ready,
            checked_at: None,
            access: Vec::new(),
            commands: Vec::new(),
            id: "agy".into(),
            name: "Google Antigravity".into(),
            default: true,
            options: vec![option(
                "model",
                "Model",
                "model",
                "gemini-4-neon",
                &[("gemini-4-neon", "Gemini 4 Neon")],
            )],
        },
    ];
    s.sync_widgets_from_model();
}

pub(super) fn context_menu(s: &mut Desktop) {
    seed_workspace(&mut s.model);
    s.model.sidebar.menu = Some(ContextMenu::preview(
        format!("thread-{}", ThreadId::from_u128(9)),
        120.0,
        280.0,
        Some(ContextSubmenu::MoveToProject),
    ));
    s.sync_widgets_from_model();
}

/// Places the thread menu and its open submenu against the lower-right window
/// edge.
pub(super) fn context_menu_edge(s: &mut Desktop) {
    seed_workspace(&mut s.model);
    s.model.sidebar.menu = Some(ContextMenu::preview(
        format!("thread-{}", ThreadId::from_u128(9)),
        s.model.panels.window_width - 12.0,
        s.model.panels.window_height - 12.0,
        Some(ContextSubmenu::Snooze),
    ));
    s.sync_widgets_from_model();
}

pub(super) fn palette(s: &mut Desktop) {
    seed_workspace(&mut s.model);
    let hits = [
        (
            11_u32,
            1_u32,
            "Make the markdown export preserve a final newline.",
        ),
        (
            11,
            2,
            "The export drops the final newline when it joins blocks.",
        ),
        (
            9,
            14,
            "Error messages end without a trailing newline on Windows",
        ),
    ]
    .map(|(thread, entry, snippet)| {
        let start = snippet.find("newline").expect("preview highlight exists");
        let end = start + "newline".len();
        SearchHit {
            thread: ThreadId::from_u128(u128::from(thread)),
            entry: EntryId::from_u128(u128::from(entry)),
            snippet: snippet.into(),
            highlights: vec![viz_client::protocol::HighlightSpan {
                start: u32::try_from(start).expect("preview offset fits u32"),
                end: u32::try_from(end).expect("preview offset fits u32"),
            }],
        }
    })
    .into();
    preview_palette(s, "newline", hits);
}

pub(super) fn palette_open(s: &mut Desktop) {
    seed_workspace(&mut s.model);
    preview_palette(s, "", Vec::new());
}

fn preview_palette(s: &mut Desktop, query: &str, hits: Vec<SearchHit>) {
    let palette = &mut s.model.palette;
    palette.open = true;
    palette.query = query.into();
    palette.filter = query.trim().to_lowercase();
    palette.search = PaletteSearch::Complete(Ok(hits));
    s.sync_widgets_from_model();
}

pub(super) fn attachments(s: &mut Desktop) {
    seed_workspace(&mut s.model);
    s.model.cache_mut().open_thread_mut(THREAD).transcript =
        transcript(&["export-before.png", "notes.md"]);
    s.model.composer.draft.attachments = vec![
        DraftAttachment {
            id: viz_client::core::RefId::new(),
            name: "Screenshot 2026-11-18.png".into(),
            mime: "image/png".into(),
            bytes: bytes::Bytes::new(),
        },
        DraftAttachment {
            id: viz_client::core::RefId::new(),
            name: "export.log".into(),
            mime: "text/plain".into(),
            bytes: bytes::Bytes::from_static(b"line 1\nline 2\n"),
        },
    ];
    let draft = &mut s.model.composer.draft;
    let refs = draft
        .attachments
        .iter()
        .map(DraftAttachment::pill)
        .collect::<Vec<_>>();
    viz_client::core::codec::append(draft, refs);

    s.sync_widgets_from_model();
}

pub(super) fn empty(s: &mut Desktop) {
    seed_workspace(&mut s.model);
    s.model.cache_mut().open_thread_mut(THREAD).transcript = Transcript::default();
    s.sync_widgets_from_model();
}

pub(super) fn loading(s: &mut Desktop) {
    seed_workspace(&mut s.model);
    select_preview(&mut s.model, ThreadId::from_u128(10));
    s.sync_widgets_from_model();
}

pub(super) fn projects(s: &mut Desktop) {
    seed_workspace(&mut s.model);
    s.model.cache_mut().push_project(Project {
        id: viz_client::protocol::ProjectId::from_u128(3),
        settings: viz_client::protocol::ProjectSettings::default(),
        name: "Release scripts".into(),
        path: "/work/release-scripts".into(),
        created_at: 0,
        git: false,
        branch: None,
    });
    s.model.sidebar.project_filter = ProjectFilter::Project("/work/workbench".into());
    s.sync_widgets_from_model();
}

pub(super) fn draft_worktree(s: &mut Desktop) {
    new_agent(s);
    seed_checkouts(&mut s.model);
    if let Some(draft) = s.model.selection.new_thread_mut() {
        draft.worktree = Some(WorktreeTarget::New {
            base: None,
            branch: None,
        });
    }
    s.model.composer.open_picker = Some(checkout::DRAFT_CHECKOUT.into());
    s.sync_widgets_from_model();
}

pub(super) fn move_thread(s: &mut Desktop) {
    seed_workspace(&mut s.model);
    seed_checkouts(&mut s.model);
    select_preview(&mut s.model, ThreadId::from_u128(10));
    let open = s.model.cache_mut().open_thread_mut(ThreadId::from_u128(10));
    open.transcript = transcript(&[]);
    open.loading = false;
    s.model.composer.open_picker = Some(checkout::THREAD_CHECKOUT.into());
    s.sync_widgets_from_model();
}

pub(super) fn environments(s: &mut Desktop) {
    seed_workspace(&mut s.model);
    s.model.connection.environments = vec![
        Environment {
            id: "local".into(),
            url: None,
            status: EnvironmentStatus::Local,
        },
        Environment {
            id: "workstation".into(),
            url: Some("https://workstation.tailnet.ts.net".into()),
            status: EnvironmentStatus::Reachable,
        },
        Environment {
            id: "build-box".into(),
            url: Some("https://build-box.tailnet.ts.net".into()),
            status: EnvironmentStatus::Unreachable,
        },
    ];
    s.model.sidebar.env_menu = true;
    s.sync_widgets_from_model();
}

pub(super) fn offline(s: &mut Desktop) {
    s.model.connection.status = Status::Error(
        "connection refused (os error 111): could not reach viz-server at unix:///run/user/1000/viz/rpc.sock"
            .into(),
    );
    s.model.connection.endpoint = Some("unix:///run/user/1000/viz/rpc.sock".into());
    s.sync_widgets_from_model();
}

pub(super) fn delete(s: &mut Desktop) {
    seed_workspace(&mut s.model);
    s.model.sidebar.edit = Some(SidebarEdit::DeleteThread(THREAD));
    s.sync_widgets_from_model();
}

pub(super) fn overflow(s: &mut Desktop) {
    seed_workspace(&mut s.model);
    if let Some(thread) = s.model.cache_mut().summary_mut(THREAD) {
        thread.title = "Which Rust edition does /home/vidhanio/Projects/viz/Cargo.toml use, and \
                      does every crate in the workspace inherit it?"
            .into();
    }
    s.model.sidebar.edit = Some(SidebarEdit::DeleteThread(THREAD));
    s.sync_widgets_from_model();
    s.preview_toast(
        "Couldn’t open /home/vidhanio/Projects/viz/crates/viz-desktop/src/sidebar/actions.rs \
         for writing",
        "error: failed to write \
         /home/vidhanio/Projects/viz/target/preview/export-markdown-notes-4f1c2a/crates/\
         viz-desktop/src/ui/mod.rs: Permission denied (os error 13)\nhint: check the \
         directory’s owner\nhint: or remove it and start the thread again\nnote: the server \
         kept the previous version on disk",
    );
    s.preview_toast("Offline", "The server disconnected.");
}
