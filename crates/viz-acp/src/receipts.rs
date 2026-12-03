//! Correlates viz tool results with the ACP tool calls that received them.
//!
//! An MCP call reaching viz does not name the ACP tool call it belongs to,
//! and putting a marker in the result would show it to the model. Instead,
//! each call viz answers is recorded with its tool name and arguments, and the
//! ACP call reporting the same tool with the same input claims it. Two
//! identical calls in one turn are claimed in order.

use std::sync::Mutex;

use serde_json::Value;
use viz_protocol::{ThreadId, ToolCall, VizLink};

/// Calls viz answered during one turn.
#[derive(Debug, Default)]
pub struct Receipts {
    calls: Mutex<ReceiptBook>,
}

#[derive(Debug)]
struct Issued {
    args: Value,
    link: VizLink,
    claimed_by: Option<String>,
}

impl Receipts {
    /// Records a viz tool's answer for the ACP call that made it.
    ///
    /// # Panics
    /// Panics if the receipts lock is poisoned.
    pub(super) fn issue(
        &self,
        tool: &str,
        args: Value,
        child: Option<ThreadId>,
        environment: Option<String>,
    ) {
        let issued = Issued {
            args,
            link: VizLink {
                tool: tool.to_owned(),
                child,
                environment,
            },
            claimed_by: None,
        };
        self.with_book(|book| book.calls.push(issued));
    }

    pub(super) fn with_book<T>(&self, fold: impl FnOnce(&mut ReceiptBook) -> T) -> T {
        fold(&mut self.calls.lock().expect("receipts lock poisoned"))
    }
}

#[derive(Debug, Default)]
pub struct ReceiptBook {
    calls: Vec<Issued>,
}

impl ReceiptBook {
    /// The link of the viz call `call` made, once viz has answered it.
    pub fn claim(&mut self, call: &ToolCall) -> Option<VizLink> {
        let labels = [call.name.as_deref(), Some(call.title.as_str())];
        let names_tool = |tool: &str| labels.into_iter().flatten().any(|label| names(label, tool));
        let matches = |issued: &Issued| {
            names_tool(&issued.link.tool)
                && call
                    .raw_input
                    .as_ref()
                    .is_none_or(|input| contains(input, &issued.args, 2))
        };
        let issued = self
            .calls
            .iter_mut()
            .filter(|issued| matches(issued))
            .find(|issued| {
                issued
                    .claimed_by
                    .as_deref()
                    .is_none_or(|claimant| claimant == call.id)
            })?;
        issued.claimed_by = Some(call.id.clone());
        Some(issued.link.clone())
    }
}

/// Whether a harness's tool name (`mcp__viz__thread_launch`,
/// `viz.thread_launch`, `viz/thread_launch`, ...) names viz tool `tool`.
fn names(name: &str, tool: &str) -> bool {
    name.strip_suffix(tool).is_some_and(|prefix| {
        prefix.is_empty() || (prefix.contains("viz") && prefix.ends_with(['_', '.', '/', ':', ' ']))
    })
}

/// Whether `input` is `args`, or holds it up to `depth` levels down, as
/// harnesses that wrap MCP arguments in their own envelope report it.
fn contains(input: &Value, args: &Value, depth: u8) -> bool {
    input == args
        || (depth > 0
            && match input {
                Value::Object(fields) => fields
                    .values()
                    .any(|value| contains(value, args, depth - 1)),
                Value::Array(items) => items.iter().any(|value| contains(value, args, depth - 1)),
                _ => false,
            })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn call(id: &str, name: &str, input: Value) -> ToolCall {
        let mut call = ToolCall::new(id.to_owned());
        call.name = Some(name.to_owned());
        call.raw_input = Some(input);
        call
    }

    #[test]
    fn claims_by_tool_and_arguments_in_order() {
        let receipts = Receipts::default();
        let args = json!({ "text": "go" });
        receipts.issue("delegate_task", args.clone(), None, None);
        receipts.issue("delegate_task", args.clone(), None, Some("far".into()));
        receipts.with_book(|book| {
            let first = book
                .claim(&call("a", "mcp__viz__delegate_task", args.clone()))
                .unwrap();
            assert_eq!(first.environment, None);
            // A later report of the same call keeps its claim.
            assert_eq!(
                book.claim(&call("a", "mcp__viz__delegate_task", args.clone())),
                Some(first)
            );
            let wrapped = json!({ "server": "viz", "arguments": args });
            let second = book
                .claim(&call("b", "viz.delegate_task", wrapped))
                .unwrap();
            assert_eq!(second.environment.as_deref(), Some("far"));
            assert_eq!(
                book.claim(&call("c", "mcp__viz__delegate_task", args.clone())),
                None
            );
        });
    }

    #[test]
    fn ignores_other_tools_and_inputs() {
        let receipts = Receipts::default();
        receipts.issue("thread_send", json!({ "text": "go" }), None, None);
        receipts.with_book(|book| {
            assert_eq!(
                book.claim(&call("a", "other__thread_send", json!({ "text": "go" }))),
                None
            );
            assert_eq!(
                book.claim(&call("a", "mcp__viz__thread_send", json!({ "text": "no" }))),
                None
            );
        });
    }
}
