//! `viz schema`: the operations registry as data, for scripts and agents
//! that discover what the server answers and which command projects it.

use std::io::{self, Write as _};

use serde::Serialize;

use crate::{context::Exit, error::Result};

/// One registered operation.
#[derive(Debug, Serialize)]
struct Operation {
    /// The method name on the wire.
    name: &'static str,
    /// The owner that handles it: the shared server, or the caller's
    /// connection.
    lane: &'static str,
    /// The callers allowed to invoke it.
    scope: &'static [&'static str],
    /// `revisioned` when its result carries the workspace revision its write
    /// published, else `plain`.
    result: &'static str,
    /// `bulk` when its request or result can carry a whole file or blob,
    /// else `small`.
    payload: &'static str,
    /// The command that runs it alone, when one does.
    command: Option<String>,
}

/// `RetrySetup` as the command line spells it: `retry-setup`.
fn kebab(verb: &str) -> String {
    let mut out = String::with_capacity(verb.len() + 4);
    for (index, letter) in verb.char_indices() {
        if letter.is_ascii_uppercase() && index > 0 {
            out.push('-');
        }
        out.push(letter.to_ascii_lowercase());
    }
    out
}

macro_rules! schema_rows {
    (@scope OP) => { &["operator"] };
    (@scope OP_PEER) => { &["operator", "peer"] };
    (@scope THREAD) => { &["thread"] };
    (@scope OP_THREAD) => { &["operator", "thread"] };
    (@scope OP_PEER_THREAD) => { &["operator", "peer", "thread"] };
    (@payload Small) => { "small" };
    (@payload Bulk) => { "bulk" };
    (
        $(cli $path:literal $group:ident {
            $($verb:ident: $lane:ident $params:ty => $name:literal, $response:ty, $scope:ident, $write:ident, $payload:ident;)*
        })*
        internal {
            $($internal_lane:ident $internal_params:ty => $internal_name:literal, $internal_response:ty, $internal_scope:ident, $internal_write:ident, $internal_payload:ident;)*
        }
    ) => {
        fn operations() -> Vec<Operation> {
            vec![
                $($(Operation {
                    name: $name,
                    lane: stringify!($lane),
                    scope: schema_rows!(@scope $scope),
                    result: stringify!($write),
                    payload: schema_rows!(@payload $payload),
                    command: Some(format!("viz {} {}", $path, kebab(stringify!($verb)))),
                },)*)*
                $(Operation {
                    name: $internal_name,
                    lane: stringify!($internal_lane),
                    scope: schema_rows!(@scope $internal_scope),
                    result: stringify!($internal_write),
                    payload: schema_rows!(@payload $internal_payload),
                    command: None,
                },)*
            ]
        }
    };
}

viz_protocol::operations!(schema_rows);

/// Prints every operation, as JSON with `json`.
pub fn print(json: bool) -> Result<Exit> {
    let mut operations = operations();
    operations.sort_by_key(|operation| operation.name);
    let mut out = io::stdout().lock();
    if json {
        serde_json::to_writer_pretty(&mut out, &operations)?;
        writeln!(out)?;
        return Ok(Exit::Success);
    }
    for operation in &operations {
        let command = operation.command.as_deref().unwrap_or("");
        writeln!(
            out,
            "{:<24} {:<9} {:<15} {command}",
            operation.name,
            operation.lane,
            operation.scope.join(",")
        )?;
    }
    Ok(Exit::Success)
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory as _;

    use super::operations;

    /// Every command the schema names is one the command line has.
    #[test]
    fn schema_commands_exist() {
        let root = crate::Cli::command();
        for command in operations()
            .into_iter()
            .filter_map(|operation| operation.command)
        {
            let found = command
                .split(' ')
                .skip(1)
                .try_fold(&root, |node, word| node.find_subcommand(word));
            assert!(found.is_some(), "`{command}` is not a command");
        }
    }
}
