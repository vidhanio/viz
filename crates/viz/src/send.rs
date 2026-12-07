//! `viz send`: a prompt, after anything piped to stdin, to a thread; prints
//! the answer.

use std::io::{self, IsTerminal as _, Read as _};

use clap::Args;
use viz_client::{
    Submission, placement,
    protocol::{ListThreads, Prompt, SendInput},
};

use crate::{
    context::{Context, Exit},
    error::{Error, Result},
    launch::{Accepted, KeyArgs, TargetArgs},
    wait::{Timeout, Waited},
};

#[derive(Debug, Args)]
pub struct SendArgs {
    #[command(flatten)]
    target: TargetArgs,
    #[command(flatten)]
    key: KeyArgs,
    #[command(flatten)]
    timeout: Timeout,
    /// The prompt.
    prompt: Vec<String>,
}

impl SendArgs {
    /// Sends the prompt to the target thread, launching one for this
    /// directory when none is named, and waits for the answer.
    pub async fn run(self, context: &Context) -> Result<Exit> {
        let text = self.text()?;
        let TargetArgs {
            resume_latest,
            thread,
            launch,
        } = self.target;
        let project = launch.project(context).await?;
        let thread = match (thread, resume_latest) {
            (Some(thread), _) => Some(thread),
            (None, true) => {
                let threads = context
                    .client
                    .request(&ListThreads::default())
                    .await?
                    .threads;
                let latest = placement::latest(&threads, project.0.as_deref());
                Some(latest.ok_or(Error::NoEarlierThread)?)
            }
            (None, false) => None,
        };
        let prompt = Some(Prompt::new(text));
        let submission = match thread {
            Some(thread) => Submission::Send(SendInput {
                thread,
                prompt,
                request_id: None,
            }),
            None => launch.submission(project, prompt, None),
        };
        let accepted = Accepted::submit(context, submission, self.key.key()).await?;
        let waited = Waited::for_thread(context, accepted.thread, accepted.run, self.timeout).await;
        Waited::settle(accepted.thread, waited)?.print(context)
    }

    /// Piped stdin, then the prompt arguments.
    ///
    /// # Errors
    /// [`Error::NothingToSend`] when both are blank.
    fn text(&self) -> Result<String> {
        let mut text = String::new();
        if !io::stdin().is_terminal() {
            io::stdin()
                .read_to_string(&mut text)
                .map_err(|source| Error::Read("stdin", source))?;
        }
        let prompt = self.prompt.join(" ");
        if !prompt.trim().is_empty() {
            if !text.trim().is_empty() {
                text.push_str("\n\n");
            }
            text.push_str(&prompt);
        }
        if text.trim().is_empty() {
            return Err(Error::NothingToSend);
        }
        Ok(text)
    }
}
