//! Questions a harness asks during a run: the open ones with their whole
//! bodies, how they read, and answers given on the command line.

use std::{collections::BTreeMap, io};

use clap::Args;
use serde::Serialize;
use viz_client::{
    Client, HydrateThreadState as _,
    protocol::{
        HarnessRequestId, ReadThreadState, RequestAnswer, RequestBody, RequestBodyView,
        RequestState, RunRequest, ThreadId,
    },
};

use crate::{
    context::{Assignment, WriteText},
    error::{AnswerError, Error, Result},
};

/// An open question with its whole body, so it can be shown and answered.
/// Serializes as its request, body inline.
#[derive(Debug, Clone, Serialize)]
#[serde(transparent)]
pub struct Question {
    request: RunRequest,
    #[serde(skip)]
    body: RequestBody,
}

impl Question {
    /// `request` with its whole body, read separately when the reply
    /// deferred it.
    pub async fn hydrate(client: &Client, mut request: RunRequest) -> Result<Self> {
        let body = match &request.body {
            RequestBodyView::Inline(body) => body.clone(),
            RequestBodyView::Deferred { .. } => {
                viz_client::content::request_body(client, request.thread, request.id).await?
            }
        };
        request.body = RequestBodyView::Inline(body.clone());
        Ok(Self { request, body })
    }

    /// Every open question of `thread`, oldest first.
    pub async fn open(client: &Client, thread: ThreadId) -> Result<Vec<Self>> {
        let mut state = client.request(&ReadThreadState { thread }).await?.state;
        state.hydrate_thread_state(client, thread).await?;
        Self::pending(client, state.requests).await
    }

    /// The pending requests among `requests`, hydrated.
    pub async fn pending(client: &Client, requests: Vec<RunRequest>) -> Result<Vec<Self>> {
        let mut open = Vec::new();
        for request in requests {
            if matches!(request.state, RequestState::Pending) {
                open.push(Self::hydrate(client, request).await?);
            }
        }
        Ok(open)
    }

    /// The question `request` names, or the only one open.
    ///
    /// # Errors
    /// When `request` is not open, none is, or several are and none was named.
    pub fn choose(
        open: Vec<Self>,
        thread: ThreadId,
        request: Option<HarnessRequestId>,
    ) -> Result<Self> {
        if let Some(request) = request {
            return open
                .into_iter()
                .find(|question| question.id() == request)
                .ok_or(Error::NoRequest { thread, request });
        }
        match <[Self; 1]>::try_from(open) {
            Ok([only]) => Ok(only),
            Err(open) if open.is_empty() => Err(Error::NoQuestion(thread)),
            Err(open) => Err(Error::ManyQuestions {
                thread,
                requests: open.iter().map(Self::id).collect(),
            }),
        }
    }

    pub const fn id(&self) -> HarnessRequestId {
        self.request.id
    }

    pub const fn request(&self) -> &RunRequest {
        &self.request
    }

    pub fn message(&self) -> &str {
        self.body.message()
    }
}

impl WriteText for Question {
    /// The question, and the fields an answer fills in.
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        match &self.body {
            RequestBody::Question { message, fields } => {
                writeln!(out, "\nquestion {}: {message}", self.id())?;
                for field in fields {
                    let required = if field.required { ", required" } else { "" };
                    writeln!(
                        out,
                        "  --field {}=…  ({}{required})",
                        field.name, field.title
                    )?;
                }
            }
            RequestBody::Url { message, url, .. } => {
                writeln!(out, "\nurl request {}: {message}", self.id())?;
                writeln!(out, "  url: {url}")?;
                writeln!(out, "  answer with no fields to confirm, or `--decline`")?;
            }
        }
        Ok(())
    }
}

/// An answer to a question, from the command line.
#[derive(Debug, Args)]
pub struct AnswerArgs {
    /// The answer, for a question with one field.
    text: Vec<String>,
    /// Answer a named field: `--field name=value`. Repeatable.
    #[arg(long = "field", value_parser = Assignment::parse)]
    fields: Vec<Assignment>,
    /// Decline to answer.
    #[arg(long, conflicts_with_all = ["text", "fields"])]
    decline: bool,
}

impl AnswerArgs {
    /// The answer to `question`, each field parsed as its form expects.
    pub fn answer(self, question: &Question) -> Result<RequestAnswer, AnswerError> {
        if self.decline {
            return Ok(RequestAnswer::Decline);
        }
        let fields = match &question.body {
            RequestBody::Question { fields, .. } => fields.as_slice(),
            RequestBody::Url { .. } => {
                if let Some(first) = self.fields.into_iter().next() {
                    return Err(AnswerError::NoField(first.name));
                }
                if !self.text.join(" ").trim().is_empty() {
                    return Err(AnswerError::NotOneField(0));
                }
                return Ok(RequestAnswer::Accept {
                    fields: BTreeMap::new(),
                });
            }
        };
        let mut given = self.fields;
        let text = self.text.join(" ");
        if !text.trim().is_empty() {
            let [field] = fields else {
                return Err(AnswerError::NotOneField(fields.len()));
            };
            given.push(Assignment {
                name: field.name.clone(),
                value: text,
            });
        }
        let mut values = BTreeMap::new();
        for Assignment { name, value } in given {
            let Some(field) = fields.iter().find(|field| field.name == name) else {
                return Err(AnswerError::NoField(name));
            };
            match field.parse_text(value) {
                Ok(value) => values.insert(name, value),
                Err(source) => return Err(AnswerError::Field { name, source }),
            };
        }
        for field in fields {
            if field.required && !values.contains_key(&field.name) {
                return Err(AnswerError::Required(field.name.clone()));
            }
        }
        Ok(RequestAnswer::Accept { fields: values })
    }
}
