//! Commands generated from the operations registry: one subcommand per
//! operation a CLI noun projects directly. The registry names each group and
//! verb; the command's arguments are its params' own, or a typed adapter's.

use viz_client::protocol::Method;

use crate::{
    context::{Context, Exit},
    error::Result,
};

/// An operation that runs as one CLI command: how its arguments become
/// params, and how its result prints.
pub trait Leaf: Method {
    /// The command's arguments: the params themselves, or an adapter for
    /// arguments a person writes differently.
    type Args: clap::Args + clap::FromArgMatches + std::fmt::Debug;

    /// The params `args` name. Params that are their own arguments are ready
    /// at once.
    fn params(args: &Self::Args, context: &Context) -> impl Future<Output = Result<Self>>;

    /// Prints `response` to the request `params` made, and returns the exit
    /// status it means.
    fn present(
        args: Self::Args,
        params: Self,
        response: Self::Response,
        context: &Context,
    ) -> Result<Exit>;
}

/// Runs `args` as operation `M`.
async fn run<M: Leaf>(args: M::Args, context: &Context) -> Result<Exit> {
    let params = M::params(&args, context).await?;
    let response = context.client.request(&params).await?;
    M::present(args, params, response, context)
}

/// Generates one subcommand enum per registry group, and its dispatch.
macro_rules! cli_operations {
    (
        $(cli $path:literal $group:ident {
            $($verb:ident: $lane:ident $params:ty => $name:literal, $response:ty, $scope:ident, $write:ident;)*
        })*
        internal { $($internal:tt)* }
    ) => {
        $(
            #[derive(Debug, clap::Subcommand)]
            pub enum $group {
                $($verb(<$params as Leaf>::Args),)*
            }

            impl $group {
                pub async fn run(self, context: &Context) -> Result<Exit> {
                    match self {
                        $(Self::$verb(args) => run::<$params>(args, context).await,)*
                    }
                }
            }
        )*
    };
}

viz_protocol::operations!(cli_operations);

#[cfg(test)]
mod tests {
    use std::fmt::Debug;

    use clap::{Args, Command, FromArgMatches};
    use proptest::prelude::*;
    use serde::{Serialize, de::DeserializeOwned};
    use serde_json::Value;
    use viz_client::protocol::{
        BotHandle, CreateBot, DeleteThread, ForkThread, HarnessOptions, ListBots, ListEnvironments,
        ListHarnesses, ListProjects, ReadBotHistory, RemoveWorktree, RetrySetup, RevertBot,
        ShowBot, ThreadId,
    };

    /// The command line that says what `wire` says, written from the
    /// command's own arguments: `--name=value` per named field, a repeat per
    /// list item, a bare flag for `true`, and positionals after `--` so no
    /// value reads as an option.
    fn command_line(command: &Command, wire: &Value) -> Vec<String> {
        let mut named = Vec::new();
        let mut positional = Vec::new();
        for arg in command.get_arguments() {
            let values = match &wire[arg.get_id().as_str()] {
                Value::Null | Value::Bool(false) => continue,
                Value::Array(items) => items.iter().map(text).collect(),
                value @ (Value::Bool(true)
                | Value::Number(_)
                | Value::String(_)
                | Value::Object(_)) => {
                    vec![text(value)]
                }
            };
            match arg.get_long() {
                Some(long) if wire[arg.get_id().as_str()] == Value::Bool(true) => {
                    named.push(format!("--{long}"));
                }
                Some(long) => named.extend(values.iter().map(|value| format!("--{long}={value}"))),
                None => positional.extend(values),
            }
        }
        named.push("--".to_owned());
        named.extend(positional);
        named
    }

    fn text(value: &Value) -> String {
        if let Value::String(text) = value {
            text.clone()
        } else {
            value.to_string()
        }
    }

    /// Checks that `params` written as a command line parse to what its wire
    /// form decodes to.
    fn agrees<P>(params: &P) -> Result<(), TestCaseError>
    where
        P: Args + FromArgMatches + Serialize + DeserializeOwned + PartialEq + Debug,
    {
        let wire = serde_json::to_value(params)?;
        let command = P::augment_args(Command::new("viz").no_binary_name(true));
        let line = command_line(&command, &wire);
        let matches = command.try_get_matches_from(&line)?;
        let parsed = P::from_arg_matches(&matches)?;
        prop_assert_eq!(parsed, serde_json::from_value::<P>(wire)?, "{:?}", line);
        Ok(())
    }

    proptest! {
        /// Every command generated from its params reads its arguments as
        /// the wire reads the params, optional and flag fields included.
        #[test]
        fn command_line_and_wire_inputs_agree(
            thread in any::<u128>().prop_map(ThreadId::from_u128),
            title in proptest::option::of("\\PC*"),
            remove_worktree in any::<bool>(),
            harness in "\\PC*",
            model in "\\PC*",
            path in "\\PC*",
            force in any::<bool>(),
            handle in "[a-z0-9][a-z0-9_-]{0,31}".prop_map(|text| text.parse::<BotHandle>()),
            name in proptest::option::of("\\PC*"),
            limit in any::<u16>(),
            revision in "\\PC*",
        ) {
            let handle = handle?;
            agrees(&ListEnvironments {})?;
            agrees(&ListHarnesses {})?;
            agrees(&HarnessOptions { harness, model })?;
            agrees(&RetrySetup { thread })?;
            agrees(&ForkThread { thread, title })?;
            agrees(&DeleteThread { thread, remove_worktree })?;
            agrees(&ListProjects {})?;
            agrees(&RemoveWorktree { path, force })?;
            agrees(&ListBots {})?;
            agrees(&ShowBot { handle: handle.clone() })?;
            agrees(&CreateBot { handle: handle.clone(), name })?;
            agrees(&ReadBotHistory { handle: handle.clone(), limit })?;
            agrees(&RevertBot { handle, revision })?;
        }
    }
}
