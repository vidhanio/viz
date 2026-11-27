//! Typed Git requests on the active session.

use viz_client::{
    Client,
    protocol::{BranchList, InitRepository, ListBranches, ThreadId, UnwatchGit, WatchGit},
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
    pub(super) async fn watch_git(&mut self, next: Option<ThreadId>) -> viz_client::Result<()> {
        if let Some(previous) = self.git_watched.take() {
            self.client
                .request(&UnwatchGit { thread: previous })
                .await?;
        }
        if let Some(thread) = next.filter(|id| self.watched == Some(*id)) {
            let status = self.client.request(&WatchGit { thread }).await?;
            self.git_watched = Some(thread);
            self.dispatch(ServerMsg::Git(GitMsg::Status(thread, Some(status))));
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
