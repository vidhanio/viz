use std::{collections::HashSet, fmt::Write as _};

use viz_app::{
    AttentionRollup, EnvId, FleetState, ThreadKey, ThreadNode, TreeFilter, WorkspaceTree,
    protocol::{ThreadStatus, TurnId},
};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Target {
    Env(EnvId),
    Repo(EnvId, String),
    Thread(ThreadKey),
    Heading,
}

#[derive(Debug)]
pub struct Row {
    pub text: String,
    pub target: Target,
    pub steering: bool,
}

#[derive(Default, Debug)]
pub struct Sidebar {
    pub query: String,
    pub index: usize,
    pub folded: HashSet<Target>,
    pub show_archived: bool,
}

impl Sidebar {
    pub fn rows<'a>(
        &self,
        fleet: &'a FleetState,
        steering: &'a std::collections::BTreeMap<ThreadKey, TurnId>,
    ) -> Vec<Row> {
        let mut rows = Vec::new();
        let filter = if self.query.is_empty() {
            TreeFilter::with_archived(self.show_archived)
        } else {
            TreeFilter {
                show_archived: self.show_archived,
                query: Some(self.query.clone()),
            }
        };
        for env in WorkspaceTree::filtered(fleet, &filter).envs {
            if self.section(
                &mut rows,
                Target::Env(env.id.clone()),
                &format!("@{}", env.id),
                env.attention,
            ) {
                continue;
            }
            if !env.bots.is_empty() {
                rows.push(Row {
                    text: "BOTS".into(),
                    target: Target::Heading,
                    steering: false,
                });
            }
            for bot in env.bots {
                let is_steering =
                    bot.status == ThreadStatus::Steering || steering.contains_key(&bot.home);
                rows.push(Row {
                    text: format!(
                        " {} {}",
                        if is_steering {
                            "◆"
                        } else {
                            glyph(bot.status, bot.unread)
                        },
                        bot.info.name
                    ),
                    target: Target::Thread(bot.home),
                    steering: is_steering,
                });
                children(&mut rows, &bot.children, "  ", steering);
            }
            rows.push(Row {
                text: "REPOSITORIES".into(),
                target: Target::Heading,
                steering: false,
            });
            for repo in env.repos {
                if !self.section(
                    &mut rows,
                    Target::Repo(env.id.clone(), repo.repo),
                    &repo.label,
                    repo.attention,
                ) {
                    children(&mut rows, &repo.threads, "", steering);
                }
            }
        }
        rows
    }

    fn section(
        &self,
        rows: &mut Vec<Row>,
        target: Target,
        label: &str,
        attention: AttentionRollup,
    ) -> bool {
        let folded = self.query.is_empty() && self.folded.contains(&target);
        let arrow = if folded { "›" } else { "⌄" };
        let mut text = format!("{arrow} {label}");
        for (symbol, count) in [
            ("?", attention.waiting_question),
            ("!", attention.error),
            ("●", attention.working),
            ("•", attention.unread),
        ] {
            if count > 0 {
                let _written = write!(text, " {symbol}{count}");
            }
        }
        rows.push(Row {
            text,
            target,
            steering: false,
        });
        folded
    }
}

fn children(
    rows: &mut Vec<Row>,
    nodes: &[ThreadNode],
    indent: &str,
    steering: &std::collections::BTreeMap<ThreadKey, TurnId>,
) {
    for (index, node) in nodes.iter().enumerate() {
        let connector = if indent.is_empty() {
            " "
        } else if index + 1 == nodes.len() {
            "└"
        } else {
            "├"
        };
        let badge = node
            .badge()
            .map(|name| format!("{name} "))
            .unwrap_or_default();
        let is_steering = node.status == ThreadStatus::Steering || steering.contains_key(&node.key);
        let archived = if node.summary.archived {
            " (archived)"
        } else {
            ""
        };
        rows.push(Row {
            text: format!(
                "{indent}{connector}{} {badge}{}{archived}",
                if is_steering {
                    "◆"
                } else {
                    glyph(node.status, node.summary.unread)
                },
                node.title()
            ),
            target: Target::Thread(node.key.clone()),
            steering: is_steering,
        });
        children(rows, &node.children, &format!("{indent}  "), steering);
    }
}

const fn glyph(status: ThreadStatus, unread: bool) -> &'static str {
    match status {
        ThreadStatus::Working => "●",
        ThreadStatus::Steering => "◆",
        ThreadStatus::WaitingQuestion => "?",
        ThreadStatus::Error => "!",
        ThreadStatus::Idle if unread => "•",
        ThreadStatus::Idle => "·",
    }
}
