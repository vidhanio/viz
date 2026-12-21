use clap::Args;
use clap_complete::ArgValueCompleter;
use viz_protocol::{ThreadId, methods};

use crate::{
    completers::Value as CompletionValue,
    context::Context,
    error::{Exit, Result},
};
#[derive(Debug, Args)]
pub struct SearchArgs {
    /// Text to search for.
    #[arg(required = true)]
    query: Vec<String>,
    /// Restrict search to this thread.
    #[arg(long, add = ArgValueCompleter::new(CompletionValue::Thread))]
    thread: Option<ThreadId>,
    /// At most this many matches.
    #[arg(short = 'n', long, default_value_t = 20)]
    limit: u32,
}
impl SearchArgs {
    pub async fn run(self, context: &Context) -> Result<Exit> {
        let hits = context
            .call(methods::Search {
                query: self.query.join(" "),
                thread_id: self.thread,
                limit: Some(self.limit),
            })
            .await?;
        context.print(hits.as_slice())?;
        Ok(Exit::Success)
    }
}
