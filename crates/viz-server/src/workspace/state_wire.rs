//! Bounded thread-state pages and the cursors that make every remaining
//! request and queued input reachable through paged reads.
//!
//! A watched thread's state travels in one notification, so pending forms and
//! inputs cannot simply be retained until the frame cap is reached: whatever
//! is left out would be invisible to clients. The first page always carries at
//! least one item; `requests_next` and `queue_next` carry the last included
//! item, and clients read a projected request body over the content plane.

use viz_protocol::{
    HarnessRequestId, QueuedInputSummary, RequestBody, RequestBodyView, RunId, RunRequest,
    ThreadState, limits,
};

use super::transcript::{serialized_len, truncate_owned};

/// Upper bound for one projected request body.
const REQUEST_BYTES: usize = limits::ENTRY_WIRE_BUDGET;
/// Room for pending requests in a thread-state notification, matching the
/// budget the unbounded implementation used.
const STATE_REQUESTS_BYTES: usize = 768 * limits::KIB;
/// Room for queued inputs in a thread-state notification.
const STATE_QUEUE_BYTES: usize = 64 * limits::KIB;
/// Applies the thread-state projection in place.
pub(in crate::workspace) fn project(state: &mut ThreadState) {
    let requests = std::mem::take(&mut state.requests);
    let (requests, requests_next) = request_page(requests, usize::MAX, STATE_REQUESTS_BYTES);
    state.requests = requests;
    state.requests_next = requests_next;

    let queue = std::mem::take(&mut state.queue);
    let (queue, queue_next) = queue_page(queue, usize::MAX, STATE_QUEUE_BYTES);
    state.queue = queue;
    state.queue_next = queue_next;
}

/// Projects one request body to [`REQUEST_BYTES`]. A form that does not fit
/// becomes a message preview; it is never a fabricated schema that could be
/// mistaken for one the harness supplied.
pub(in crate::workspace) fn request(mut request: RunRequest) -> RunRequest {
    if serialized_len(&request) <= REQUEST_BYTES {
        return request;
    }
    let RequestBodyView::Inline(RequestBody::Question { message, .. }) = &request.body else {
        // Requests are stored inline and projected once. A deferred body is
        // already bounded and never re-enters this projection.
        return request;
    };
    request.body = RequestBodyView::Deferred {
        message_preview: truncate_owned(message, limits::KIB),
    };
    debug_assert!(
        serialized_len(&request) <= REQUEST_BYTES,
        "request projection exceeded {REQUEST_BYTES} bytes"
    );
    request
}

/// Projects and caps one pending-request page. `requests` holds at most one
/// row beyond `limit`, so a full page can still expose its continuation
/// cursor without reading the rest of the queue.
pub(in crate::workspace) fn request_page(
    requests: Vec<RunRequest>,
    limit: usize,
    budget: usize,
) -> (Vec<RunRequest>, Option<HarnessRequestId>) {
    let mut page: Vec<RunRequest> = Vec::new();
    let mut used = 0;
    for request in requests {
        let request = self::request(request);
        let bytes = serialized_len(&request) + 1;
        if page.len() >= limit || (!page.is_empty() && used + bytes > budget) {
            let next = page.last().map(|request| request.id);
            return (page, next);
        }
        used += bytes;
        page.push(request);
    }
    (page, None)
}

/// Projects and caps one queued-input page, using the same lookahead rule as
/// [`request_page`].
pub(in crate::workspace) fn queue_page(
    inputs: Vec<QueuedInputSummary>,
    limit: usize,
    budget: usize,
) -> (Vec<QueuedInputSummary>, Option<RunId>) {
    let mut page: Vec<QueuedInputSummary> = Vec::new();
    let mut used = 0;
    for input in inputs {
        let bytes = serialized_len(&input) + 1;
        if page.len() >= limit || (!page.is_empty() && used + bytes > budget) {
            let next = page.last().map(|input| input.run);
            return (page, next);
        }
        used += bytes;
        page.push(input);
    }
    (page, None)
}

#[cfg(test)]
mod tests {
    use viz_protocol::{HarnessRequestId, Prompt, QueuedInput, RunId, ThreadId, ThreadStatus};

    use super::*;

    const THREAD: ThreadId = ThreadId::from_u128(1);

    fn request(id: u128, schema_bytes: usize) -> RunRequest {
        RunRequest {
            id: HarnessRequestId::from_u128(id),
            thread: THREAD,
            run: RunId::from_u128(id),
            created_at: 0,
            body: RequestBodyView::Inline(RequestBody::Question {
                message: "answer".into(),
                schema: serde_json::json!({
                    "type": "object",
                    "properties": {"answer": {"type": "string", "description": "x".repeat(schema_bytes)}},
                }),
            }),
            state: viz_protocol::RequestState::Pending,
        }
    }

    fn state(requests: Vec<RunRequest>, queue: Vec<QueuedInputSummary>) -> ThreadState {
        ThreadState {
            status: ThreadStatus::Working,
            harness: "echo".into(),
            project: None,
            worktree: None,
            cwd: "/tmp".into(),
            options: Vec::new(),
            commands: Vec::new(),
            attachments: viz_protocol::AttachmentCapabilities::default(),
            live: None,
            usage: None,
            requests,
            requests_next: None,
            queue,
            queue_next: None,
            held: false,
            setup_failure: None,
            capacity: None,
        }
    }

    #[test]
    fn a_large_pending_form_is_deferred_without_fabricating_a_schema() {
        let original = request(1, 300 * limits::KIB);
        let mut state = state(vec![original.clone()], Vec::new());
        project(&mut state);

        assert_eq!(state.requests.len(), 1);
        let RequestBodyView::Deferred { message_preview } = &state.requests[0].body else {
            panic!("the oversized form was not deferred");
        };
        assert_eq!(message_preview, "answer");
        assert!(serialized_len(&state.requests[0]) <= REQUEST_BYTES);
        assert_eq!(state.requests_next, None);

        let full = request(1, 300 * limits::KIB);
        let RequestBodyView::Inline(RequestBody::Question { schema, .. }) = &full.body else {
            panic!("the stored request lost its full body");
        };
        assert!(serialized_len(&full) > REQUEST_BYTES);
        assert!(schema["properties"]["answer"]["description"].is_string());
        let deferred = serde_json::to_value(&state.requests[0].body).expect("serialize body");
        assert_eq!(deferred["state"], "deferred");
        assert!(deferred.get("schema").is_none());
        assert_eq!(original, full);
    }

    #[test]
    fn requests_beyond_the_state_page_are_reachable_by_cursor() {
        let requests: Vec<_> = (1..=40).map(|id| request(id, 40 * limits::KIB)).collect();
        let mut state = state(requests.clone(), Vec::new());
        project(&mut state);

        assert_ne!(state.requests, Vec::new());
        assert!(state.requests_next.is_some());
        assert!(state.requests.len() < requests.len());

        let mut seen: Vec<_> = state.requests.iter().map(|request| request.id).collect();
        let mut after = state.requests_next;
        while let Some(cursor) = after {
            let rows: Vec<_> = requests
                .iter()
                .filter(|request| request.id > cursor)
                .take(4)
                .cloned()
                .collect();
            let (page, next) = request_page(rows, 3, limits::PAGE_WIRE_BYTES);
            assert_ne!(page, Vec::new());
            seen.extend(page.iter().map(|request| request.id));
            after = next;
        }
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), requests.len());
    }

    #[test]
    fn every_queued_input_beyond_the_state_budget_is_reachable() {
        let queue: Vec<_> = (1..=600)
            .map(|id| {
                QueuedInputSummary::from(QueuedInput {
                    run: RunId::from_u128(id),
                    prompt: Prompt::new("x".repeat(512)),
                })
            })
            .collect();
        let mut state = state(Vec::new(), queue.clone());
        project(&mut state);

        assert_ne!(state.queue, Vec::new());
        assert!(state.queue_next.is_some());
        assert!(state.queue.len() < queue.len());

        let mut seen: Vec<_> = state.queue.iter().map(|input| input.run).collect();
        let mut after = state.queue_next;
        while let Some(cursor) = after {
            let rows: Vec<_> = queue
                .iter()
                .filter(|input| input.run > cursor)
                .take(51)
                .cloned()
                .collect();
            let (page, next) = queue_page(rows, 50, limits::PAGE_WIRE_BYTES);
            assert_ne!(page, Vec::new());
            seen.extend(page.iter().map(|input| input.run));
            after = next;
        }
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), queue.len());
    }
}
