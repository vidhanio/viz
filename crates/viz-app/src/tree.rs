//! Deterministic hierarchical sidebar projection over a [`FleetState`].

use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
};

use viz_client::{ConnectionStatus, EnvId, EnvState, FleetState, ThreadKey, short_thread_id};
use viz_protocol::{BotInfo, ThreadStatus, ThreadSummary};

/// Rolled-up attention counts across a subtree, repository, bot, or
/// environment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AttentionRollup {
    pub waiting_question: usize,
    pub error: usize,
    pub working: usize,
    pub unread: usize,
}

impl AttentionRollup {
    /// Counts contributed by one thread.
    #[must_use]
    pub const fn from_thread(status: ThreadStatus, unread: bool) -> Self {
        Self {
            waiting_question: match status {
                ThreadStatus::WaitingQuestion => 1,
                ThreadStatus::Idle
                | ThreadStatus::Working
                | ThreadStatus::Steering
                | ThreadStatus::Error => 0,
            },
            error: match status {
                ThreadStatus::Error => 1,
                ThreadStatus::Idle
                | ThreadStatus::Working
                | ThreadStatus::Steering
                | ThreadStatus::WaitingQuestion => 0,
            },
            working: match status {
                ThreadStatus::Working | ThreadStatus::Steering => 1,
                ThreadStatus::Idle | ThreadStatus::WaitingQuestion | ThreadStatus::Error => 0,
            },
            unread: if unread { 1 } else { 0 },
        }
    }

    /// Adds `other`'s counts into this rollup.
    pub const fn merge(&mut self, other: Self) {
        self.waiting_question = self.waiting_question.saturating_add(other.waiting_question);
        self.error = self.error.saturating_add(other.error);
        self.working = self.working.saturating_add(other.working);
        self.unread = self.unread.saturating_add(other.unread);
    }

    /// Whether any count is non-zero.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.waiting_question == 0 && self.error == 0 && self.working == 0 && self.unread == 0
    }

    /// Whether anything in this subtree needs the user's attention: a pending
    /// question, an error, or unread activity.
    #[must_use]
    pub const fn needs_attention(&self) -> bool {
        self.waiting_question > 0 || self.error > 0 || self.unread > 0
    }
}

/// Filter applied while projecting a [`WorkspaceTree`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TreeFilter {
    /// Include archived threads when true.
    pub show_archived: bool,
    /// Case-insensitive substring filter over thread and repository metadata.
    pub query: Option<String>,
}

impl TreeFilter {
    /// Filter that includes or hides archived threads.
    #[must_use]
    pub const fn with_archived(show_archived: bool) -> Self {
        Self {
            show_archived,
            query: None,
        }
    }

    /// Filter that restricts the tree to matches for `query`.
    #[must_use]
    pub fn with_query(query: impl Into<String>) -> Self {
        Self {
            show_archived: false,
            query: Some(query.into()),
        }
    }
}

/// One thread node in the sidebar, carrying its nested subagents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadNode {
    /// Thread identity including its owning environment.
    pub key: ThreadKey,
    /// Workspace summary with live status mirrored in [`Self::status`].
    pub summary: ThreadSummary,
    /// Live status of the thread.
    pub status: ThreadStatus,
    /// The child's environment when nested under a parent in another
    /// environment; rendered as an `@env` badge.
    pub cross_env: Option<EnvId>,
    /// Nested subagent threads in deterministic order.
    pub children: Vec<Self>,
    /// Rolled-up attention counts for this thread and all descendants.
    pub attention: AttentionRollup,
}

impl ThreadNode {
    /// Display badge for a cross-environment subagent, for example `@studio`.
    #[must_use]
    pub fn badge(&self) -> Option<String> {
        self.cross_env.as_ref().map(|env| format!("@{env}"))
    }

    /// Trimmed title, falling back to the short thread identifier.
    #[must_use]
    pub fn title(&self) -> String {
        let title = self.summary.title.trim();
        if title.is_empty() {
            short_thread_id(&self.summary.id)
        } else {
            title.to_owned()
        }
    }
}

/// One bot home thread in an environment's `Bots` section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotNode {
    /// Bot catalog descriptor.
    pub info: BotInfo,
    /// Home thread key on this environment.
    pub home: ThreadKey,
    /// Home thread node for tree lookups, when its summary is visible.
    pub home_node: Option<ThreadNode>,
    /// Live status of the bot's home thread.
    pub status: ThreadStatus,
    /// Whether the bot's home thread has unread activity.
    pub unread: bool,
    /// Subagent threads spawned by the bot's home thread.
    pub children: Vec<ThreadNode>,
    /// Attention rollup for the bot's home thread and all descendants.
    pub attention: AttentionRollup,
}

/// One repository group in an environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoNode {
    /// Repository root path.
    pub repo: String,
    /// Display name (the repository directory's basename).
    pub label: String,
    /// Deterministic index into the theme's nine project inks.
    pub color_index: usize,
    /// Whether this repository is pinned in configuration.
    pub pinned: bool,
    /// Root threads in this repository, newest first.
    pub threads: Vec<ThreadNode>,
    /// Rolled-up attention counts across all threads in this repository.
    pub attention: AttentionRollup,
}

/// One environment section of the sidebar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvNode {
    /// Environment identifier.
    pub id: EnvId,
    /// Whether this is the built-in local environment.
    pub local: bool,
    /// Current connection lifecycle.
    pub status: ConnectionStatus,
    /// Bot home threads in handle order.
    pub bots: Vec<BotNode>,
    /// Repository groups, pinned first.
    pub repos: Vec<RepoNode>,
    /// Rolled-up attention counts across this environment.
    pub attention: AttentionRollup,
}

/// Projected sidebar tree for the whole fleet.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspaceTree {
    /// Environment sections in fleet order.
    pub envs: Vec<EnvNode>,
}

impl WorkspaceTree {
    /// Projects `fleet` with archived threads hidden and no filter.
    #[must_use]
    pub fn from_fleet(fleet: &FleetState) -> Self {
        Self::filtered(fleet, &TreeFilter::default())
    }

    /// Projects `fleet` with the given archive and query filter.
    #[expect(
        clippy::too_many_lines,
        reason = "one deterministic tree pass keeps parent linking, filtering, and grouping together"
    )]
    #[must_use]
    pub fn filtered(fleet: &FleetState, filter: &TreeFilter) -> Self {
        let needle = filter
            .query
            .as_deref()
            .map(str::trim)
            .filter(|query| !query.is_empty())
            .map(str::to_lowercase);

        let mut threads: BTreeMap<ThreadKey, CollectedThread> = BTreeMap::new();
        let mut bot_homes: BTreeSet<ThreadKey> = BTreeSet::new();
        for env in fleet.envs() {
            if let Some(snapshot) = env.workspace.snapshot() {
                for bot in &snapshot.bots {
                    bot_homes.insert(ThreadKey::new(env.id.clone(), bot.home_thread.clone()));
                }
            }
            for summary in env.workspace.threads() {
                let key = ThreadKey::new(env.id.clone(), summary.id.clone());
                if summary.bot.is_some() {
                    bot_homes.insert(key.clone());
                }
                if !filter.show_archived && summary.archived {
                    continue;
                }
                let status = fleet.status(&key).unwrap_or(summary.status);
                threads.insert(
                    key,
                    CollectedThread {
                        summary: summary.clone(),
                        status,
                    },
                );
            }
        }

        let mut parents: BTreeMap<ThreadKey, ThreadKey> = BTreeMap::new();
        for (key, thread) in &threads {
            if bot_homes.contains(key) {
                continue;
            }
            let Some(parent) = &thread.summary.parent else {
                continue;
            };
            let Some(parent_env) = fleet.resolve_env(&parent.env).cloned() else {
                continue;
            };
            let parent_key = ThreadKey::new(parent_env, parent.thread_id.clone());
            if parent_key == *key || !threads.contains_key(&parent_key) {
                continue;
            }
            parents.insert(key.clone(), parent_key);
        }
        break_cycles(&mut parents);

        if let Some(needle) = needle.as_deref() {
            let mut kept: BTreeSet<ThreadKey> = threads
                .iter()
                .filter(|(_, thread)| summary_matches(&thread.summary, needle))
                .map(|(key, _)| key.clone())
                .collect();
            let mut pending: Vec<ThreadKey> = kept.iter().cloned().collect();
            while let Some(key) = pending.pop() {
                if let Some(parent) = parents.get(&key).cloned()
                    && kept.insert(parent.clone())
                {
                    pending.push(parent);
                }
            }
            threads.retain(|key, _| kept.contains(key));
            parents.retain(|child, parent| kept.contains(child) && kept.contains(parent));
        }

        let mut children_by_parent: BTreeMap<ThreadKey, Vec<ThreadKey>> = BTreeMap::new();
        let mut roots: Vec<ThreadKey> = Vec::new();
        for key in threads.keys() {
            if let Some(parent) = parents
                .get(key)
                .filter(|parent| threads.contains_key(*parent))
            {
                children_by_parent
                    .entry(parent.clone())
                    .or_default()
                    .push(key.clone());
            } else {
                roots.push(key.clone());
            }
        }

        let mut order: Vec<ThreadKey> = Vec::with_capacity(threads.len());
        let mut visited: BTreeSet<ThreadKey> = BTreeSet::new();
        let mut stack: Vec<ThreadKey> = roots.iter().rev().cloned().collect();
        while let Some(key) = stack.pop() {
            if !visited.insert(key.clone()) {
                continue;
            }
            order.push(key.clone());
            let Some(children) = children_by_parent.get(&key) else {
                continue;
            };
            stack.extend(
                children
                    .iter()
                    .rev()
                    .filter(|child| !visited.contains(*child))
                    .cloned(),
            );
        }
        for key in threads.keys() {
            if !visited.contains(key) {
                order.push(key.clone());
            }
        }
        let mut built: BTreeMap<ThreadKey, ThreadNode> = BTreeMap::new();
        for key in order.iter().rev() {
            let Some(thread) = threads.get(key) else {
                continue;
            };
            let mut nodes: Vec<ThreadNode> = children_by_parent
                .get(key)
                .map(|children| {
                    children
                        .iter()
                        .filter_map(|child| built.remove(child))
                        .collect()
                })
                .unwrap_or_default();
            nodes.sort_by(thread_order);
            let mut attention = AttentionRollup::from_thread(thread.status, thread.summary.unread);
            for child in &nodes {
                attention.merge(child.attention);
            }
            let cross_env = parents
                .get(key)
                .filter(|parent| parent.env != key.env)
                .map(|_parent| key.env.clone());
            let mut summary = thread.summary.clone();
            summary.status = thread.status;
            built.insert(
                key.clone(),
                ThreadNode {
                    key: key.clone(),
                    summary,
                    status: thread.status,
                    cross_env,
                    children: nodes,
                    attention,
                },
            );
        }

        let mut env_nodes = Vec::with_capacity(fleet.envs().len());
        for env in fleet.envs() {
            let snapshot = env.workspace.snapshot();
            let bots = build_bots(
                env,
                snapshot,
                &threads,
                needle.as_deref(),
                filter.show_archived,
                &children_by_parent,
                &mut built,
            );
            let mut repos_by_path: BTreeMap<String, Vec<ThreadNode>> = BTreeMap::new();
            for root in roots.iter().filter(|key| key.env == env.id) {
                if bot_homes.contains(root) {
                    continue;
                }
                if let Some(node) = built.remove(root) {
                    repos_by_path
                        .entry(node.summary.repo.clone())
                        .or_default()
                        .push(node);
                }
            }
            for nodes in repos_by_path.values_mut() {
                nodes.sort_by(thread_order);
            }
            let pinned_repos: Vec<String> = snapshot
                .map(|snapshot| snapshot.pinned_repos.clone())
                .unwrap_or_default();
            let mut pinned_seen = BTreeSet::new();
            let mut repos = Vec::new();
            for repo in pinned_repos {
                if !pinned_seen.insert(repo.clone()) {
                    continue;
                }
                let mut repo_threads = repos_by_path.remove(&repo).unwrap_or_default();
                repo_threads.sort_by(thread_order);
                if let Some(needle) = needle.as_deref()
                    && repo_threads.is_empty()
                    && !repo.to_lowercase().contains(needle)
                {
                    continue;
                }
                repos.push(repo_node(repo, true, repo_threads));
            }
            let mut remaining: Vec<(String, Vec<ThreadNode>)> = repos_by_path.into_iter().collect();
            remaining.sort_by(|(left_repo, left_threads), (right_repo, right_threads)| {
                let left_activity = left_threads
                    .first()
                    .map_or(i64::MIN, |thread| thread.summary.updated_at);
                let right_activity = right_threads
                    .first()
                    .map_or(i64::MIN, |thread| thread.summary.updated_at);
                right_activity
                    .cmp(&left_activity)
                    .then_with(|| left_repo.cmp(right_repo))
            });
            repos.extend(
                remaining
                    .into_iter()
                    .map(|(repo, repo_threads)| repo_node(repo, false, repo_threads)),
            );
            let mut attention = AttentionRollup::default();
            for bot in &bots {
                attention.merge(bot.attention);
            }
            for repo in &repos {
                attention.merge(repo.attention);
            }
            if needle.is_some() && bots.is_empty() && repos.is_empty() {
                continue;
            }
            env_nodes.push(EnvNode {
                id: env.id.clone(),
                local: env.local,
                status: env.status.clone(),
                bots,
                repos,
                attention,
            });
        }
        Self { envs: env_nodes }
    }

    /// Environment section for `id`.
    #[must_use]
    pub fn env(&self, id: &EnvId) -> Option<&EnvNode> {
        self.envs.iter().find(|env| &env.id == id)
    }

    /// Finds a thread node anywhere in the tree.
    #[must_use]
    pub fn find_thread(&self, key: &ThreadKey) -> Option<&ThreadNode> {
        fn search<'a>(
            roots: impl IntoIterator<Item = &'a ThreadNode>,
            key: &ThreadKey,
        ) -> Option<&'a ThreadNode> {
            let mut stack: Vec<&'a ThreadNode> = roots.into_iter().collect();
            while let Some(node) = stack.pop() {
                if &node.key == key {
                    return Some(node);
                }
                stack.extend(node.children.iter());
            }
            None
        }
        for env in &self.envs {
            for bot in &env.bots {
                if let Some(node) = &bot.home_node
                    && &node.key == key
                {
                    return Some(node);
                }
                if let Some(found) = search(&bot.children, key) {
                    return Some(found);
                }
            }
            for repo in &env.repos {
                if let Some(found) = search(&repo.threads, key) {
                    return Some(found);
                }
            }
        }
        None
    }

    /// Combined attention rollup across every environment.
    #[must_use]
    pub fn attention(&self) -> AttentionRollup {
        let mut attention = AttentionRollup::default();
        for env in &self.envs {
            attention.merge(env.attention);
        }
        attention
    }

    /// Whether the tree has no environment sections.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.envs.is_empty()
    }
}

struct CollectedThread {
    summary: ThreadSummary,
    status: ThreadStatus,
}

fn summary_matches(summary: &ThreadSummary, needle: &str) -> bool {
    [
        summary.title.as_str(),
        summary.repo.as_str(),
        summary.cwd.as_str(),
        summary.harness.as_deref().unwrap_or(""),
        summary.bot.as_deref().unwrap_or(""),
        summary.id.as_str(),
    ]
    .iter()
    .any(|field| field.to_lowercase().contains(needle))
}

#[expect(
    clippy::too_many_arguments,
    reason = "bot projection consumes the tree pass's lookup maps and filter state"
)]
#[expect(
    clippy::too_many_lines,
    reason = "bot projection keeps catalog bots and synthesized homes in one readable pass"
)]
fn build_bots(
    env: &EnvState,
    snapshot: Option<&viz_protocol::WorkspaceSnapshot>,
    threads: &BTreeMap<ThreadKey, CollectedThread>,
    needle: Option<&str>,
    show_archived: bool,
    children_by_parent: &BTreeMap<ThreadKey, Vec<ThreadKey>>,
    built: &mut BTreeMap<ThreadKey, ThreadNode>,
) -> Vec<BotNode> {
    let mut by_handle: BTreeMap<String, BotNode> = BTreeMap::new();
    let mut covered_homes: BTreeSet<ThreadKey> = BTreeSet::new();
    if let Some(snapshot) = snapshot {
        for bot in &snapshot.bots {
            let home = ThreadKey::new(env.id.clone(), bot.home_thread.clone());
            covered_homes.insert(home.clone());
            let archived = env
                .workspace
                .thread_summary(&bot.home_thread)
                .is_some_and(|summary| summary.archived);
            if archived && !show_archived {
                continue;
            }
            let collected = threads.get(&home);
            let status = collected.map_or(ThreadStatus::Idle, |thread| thread.status);
            let unread = collected.is_some_and(|thread| thread.summary.unread);
            if let Some(needle) = needle {
                let matches = bot.handle.to_lowercase().contains(needle)
                    || bot.name.to_lowercase().contains(needle)
                    || collected.is_some();
                if !matches {
                    continue;
                }
            }
            let home_node = built.remove(&home);
            let children = home_node.as_ref().map_or_else(
                || take_bot_children(&home, children_by_parent, built),
                |node| node.children.clone(),
            );
            let attention = bot_attention(status, unread, &children);
            by_handle.insert(
                bot.handle.clone(),
                BotNode {
                    info: bot.clone(),
                    home,
                    home_node,
                    status,
                    unread,
                    children,
                    attention,
                },
            );
        }
    }
    for (key, thread) in threads.iter().filter(|(key, _)| key.env == env.id) {
        if covered_homes.contains(key) {
            continue;
        }
        let Some(handle) = &thread.summary.bot else {
            continue;
        };
        by_handle.entry(handle.clone()).or_insert_with(|| {
            let home_node = built.remove(key);
            let children = home_node.as_ref().map_or_else(
                || take_bot_children(key, children_by_parent, built),
                |node| node.children.clone(),
            );
            let attention = bot_attention(thread.status, thread.summary.unread, &children);
            BotNode {
                info: BotInfo {
                    handle: handle.clone(),
                    name: handle.clone(),
                    home_thread: key.id.clone(),
                    avatar: None,
                    discord_connected: false,
                },
                home: key.clone(),
                home_node,
                status: thread.status,
                unread: thread.summary.unread,
                children,
                attention,
            }
        });
    }
    by_handle.into_values().collect()
}

fn take_bot_children(
    home: &ThreadKey,
    children_by_parent: &BTreeMap<ThreadKey, Vec<ThreadKey>>,
    built: &mut BTreeMap<ThreadKey, ThreadNode>,
) -> Vec<ThreadNode> {
    let mut children: Vec<ThreadNode> = children_by_parent
        .get(home)
        .map(|children| {
            children
                .iter()
                .filter_map(|child| built.remove(child))
                .collect()
        })
        .unwrap_or_default();
    children.sort_by(thread_order);
    children
}

fn bot_attention(status: ThreadStatus, unread: bool, children: &[ThreadNode]) -> AttentionRollup {
    let mut attention = AttentionRollup::from_thread(status, unread);
    for child in children {
        attention.merge(child.attention);
    }
    attention
}

fn repo_node(repo: String, pinned: bool, mut threads: Vec<ThreadNode>) -> RepoNode {
    threads.sort_by(thread_order);
    let mut attention = AttentionRollup::default();
    for thread in &threads {
        attention.merge(thread.attention);
    }
    let label = repo_label(&repo).to_owned();
    RepoNode {
        color_index: project_color_index(&repo),
        repo,
        label,
        pinned,
        threads,
        attention,
    }
}

fn thread_order(left: &ThreadNode, right: &ThreadNode) -> Ordering {
    right
        .summary
        .updated_at
        .cmp(&left.summary.updated_at)
        .then_with(|| right.key.id.cmp(&left.key.id))
}

fn break_cycles(parents: &mut BTreeMap<ThreadKey, ThreadKey>) {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum VisitState {
        Visiting,
        Safe,
    }
    let keys: Vec<ThreadKey> = parents.keys().cloned().collect();
    let mut state: BTreeMap<ThreadKey, VisitState> = BTreeMap::new();
    for start in keys {
        if state.contains_key(&start) {
            continue;
        }
        let mut path: Vec<ThreadKey> = Vec::new();
        let mut current = start;
        loop {
            match state.get(&current).copied() {
                Some(VisitState::Safe) => break,
                Some(VisitState::Visiting) => {
                    let _ = parents.remove(&current);
                    break;
                }
                None => {
                    state.insert(current.clone(), VisitState::Visiting);
                    path.push(current.clone());
                    let Some(parent) = parents.get(&current).cloned() else {
                        break;
                    };
                    current = parent;
                }
            }
        }
        for node in path {
            state.insert(node, VisitState::Safe);
        }
    }
}

fn repo_label(repo: &str) -> &str {
    let trimmed = repo.trim_end_matches('/');
    let name = trimmed.rsplit('/').next().unwrap_or(trimmed);
    if name.is_empty() { repo } else { name }
}

/// Deterministic index in `0..9` into the theme's project inks for `repo`.
#[must_use]
pub fn project_color_index(repo: &str) -> usize {
    let hash = blake3::hash(repo.as_bytes());
    usize::from(hash.as_bytes()[0]) % 9
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attention_rollups_merge_all_four_counts() {
        let mut total = AttentionRollup::from_thread(ThreadStatus::WaitingQuestion, true);
        total.merge(AttentionRollup::from_thread(ThreadStatus::Error, false));
        total.merge(AttentionRollup::from_thread(ThreadStatus::Working, false));
        assert_eq!(total.waiting_question, 1);
        assert_eq!(total.error, 1);
        assert_eq!(total.working, 1);
        assert_eq!(total.unread, 1);
        assert!(total.needs_attention());
    }

    #[test]
    fn color_index_is_deterministic_and_in_range() {
        for repo in ["/tmp/a", "/tmp/b", "/home/viz/work/viz", ""] {
            let index = project_color_index(repo);
            assert!(index < 9);
            assert_eq!(index, project_color_index(repo));
        }
    }
}
