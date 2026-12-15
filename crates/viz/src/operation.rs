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
