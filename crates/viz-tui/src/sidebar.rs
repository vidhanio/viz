use std::{collections::HashSet, fmt::Write as _};

use viz_app::{
    AttentionRollup, EnvId, FleetState, ThreadKey, ThreadNode, TreeFilter, WorkspaceTree,
    protocol::ThreadStatus,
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
}
#[derive(Default, Debug)]
pub struct Sidebar {
    pub query: String,
    pub index: usize,
    pub steering: Option<ThreadKey>,
    pub folded: HashSet<Target>,
}
impl Sidebar {
    pub fn rows(&self, fleet: &FleetState) -> Vec<Row> {
        let mut rows = Vec::new();
        for env in WorkspaceTree::filtered(fleet, &TreeFilter::with_query(&self.query)).envs {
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
                });
            }
            for bot in env.bots {
                rows.push(Row {
                    text: format!(
                        " {} {}",
                        if self.steering.as_ref() == Some(&bot.home) {
                            "◆"
                        } else {
                            glyph(bot.status, bot.unread)
                        },
                        bot.info.name
                    ),
                    target: Target::Thread(bot.home),
                });
                self.children(&mut rows, &bot.children, "  ");
            }
            rows.push(Row {
                text: "REPOSITORIES".into(),
                target: Target::Heading,
            });
            for repo in env.repos {
                if !self.section(
                    &mut rows,
                    Target::Repo(env.id.clone(), repo.repo),
                    &repo.label,
                    repo.attention,
                ) {
                    self.children(&mut rows, &repo.threads, "");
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
        rows.push(Row { text, target });
        folded
    }

    fn children(&self, rows: &mut Vec<Row>, nodes: &[ThreadNode], indent: &str) {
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
            rows.push(Row {
                text: format!(
                    "{indent}{connector}{} {badge}{}",
                    if self.steering.as_ref() == Some(&node.key) {
                        "◆"
                    } else {
                        glyph(node.status, node.summary.unread)
                    },
                    node.title()
                ),
                target: Target::Thread(node.key.clone()),
            });
            self.children(rows, &node.children, &format!("{indent}  "));
        }
    }
}
const fn glyph(status: ThreadStatus, unread: bool) -> &'static str {
    match status {
        ThreadStatus::Working => "●",
        ThreadStatus::WaitingQuestion => "?",
        ThreadStatus::Error => "!",
        ThreadStatus::Idle if unread => "•",
        ThreadStatus::Idle => "·",
    }
}
