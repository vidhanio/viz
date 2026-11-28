//! Typed Git requests on the active session.

use viz_client::{
    Client,
    core::Event,
    protocol::{BranchList, InitRepository, ListBranches, ThreadId, UnwatchGit},
};

use super::server::Session;
use crate::update::{GitMsg, ServerMsg};

#[derive(Debug, Clone)]
pub enum Request {
    Watch(Option<ThreadId>),
    Branches {
        project: String,
        query: String,
        offset: Option<usize>,
    },
    Init(String),
}

#[derive(Debug, Clone)]
pub enum Reply {
    Branches { page: BranchList, append: bool },
    Done,
}

impl Session<'_> {
    pub(super) async fn watch_git(
        &mut self,
        next: Option<ThreadId>,
        generation: crate::model::Ticket,
    ) -> viz_client::Result<()> {
        if let Some((previous, _)) = self.git_watched.take() {
            self.core.apply(Event::UnwatchGit);
            self.client
                .request(&UnwatchGit { thread: previous })
                .await?;
        }
        if let Some(thread) = next.filter(|id| self.watched == Some(*id)) {
            let change =
                Self::execute(&self.client, &mut self.core, Event::WatchGit(thread)).await?;
            self.git_watched = Some((thread, generation));
            if let Some(change) = change {
                self.on_change(change);
            }
        }
        Ok(())
    }
}

pub(super) async fn execute(
    client: Client,
    thread: ThreadId,
    serial: crate::model::Ticket,
    request: Request,
) -> ServerMsg {
    let result = git_request(&client, request)
        .await
        .map_err(|error| error.to_string());
    ServerMsg::Git(GitMsg::Reply {
        thread,
        serial,
        result,
    })
}

async fn git_request(client: &Client, request: Request) -> viz_client::Result<Reply> {
    Ok(match request {
        Request::Watch(_) => unreachable!("watch is handled by the session"),
        Request::Branches {
            project,
            query,
            offset,
        } => Reply::Branches {
            page: client
                .request(&ListBranches {
                    project,
                    query: Some(query),
                    offset,
                    limit: Some(50),
                })
                .await?,
            append: offset.is_some(),
        },
        Request::Init(path) => {
            client.request(&InitRepository { path }).await?;
            Reply::Done
        }
    })
}
