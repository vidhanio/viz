//! Per-thread subscription operations owned by the connection task.

use viz_protocol::{
    EntryCursor, EntryPage, NoticeLevel, SubscriptionId, ThreadEvent, ThreadId, methods,
};

use super::{ConnectionTask, PendingSubscribe, Reply, RpcEvent, SubscribeOrigin, WireOp};
use crate::{
    client::{Notice, NoticeKind},
    error::Error,
    workspace::{ThreadSync, older_cursor},
};
impl ConnectionTask {
    #[expect(
        clippy::too_many_arguments,
        reason = "the command carries the request identity, expected cursor, page, and reply"
    )]
    pub(super) fn prepend_page(
        &mut self,
        id: ThreadId,
        subscription_id: &SubscriptionId,
        cursor: &EntryCursor,
        page: EntryPage,
        reply: Reply<bool>,
    ) {
        let Some(view) = self.workspace.thread(&id) else {
            let _sent = reply.send(Err(Error::ThreadNotOpen(id)));
            return;
        };
        if view.subscription_id() != subscription_id
            || older_cursor(view.entries()).as_ref() != Some(cursor)
        {
            let has_more = view.has_more_older();
            let _sent = reply.send(Ok(has_more));
            return;
        }
        let has_more = page.has_more;
        self.workspace.prepend_page(&id, page);
        self.publish();
        let _sent = reply.send(Ok(has_more));
    }

    pub(super) fn open_thread(&mut self, id: ThreadId, reply: Reply<()>) {
        self.open_threads.insert(id.clone());
        if self.live.is_none() {
            let _sent = reply.send(Ok(()));
            return;
        }
        if let Some(state) = self.subs.get_mut(&id)
            && let Some(pending) = &mut state.pending
        {
            pending.waiters.push(reply);
            return;
        }
        if self.workspace.thread(&id).is_some() {
            let _sent = reply.send(Ok(()));
            return;
        }
        let attempt_id = self.next_attempt_id();
        let state = self.subs.entry(id.clone()).or_default();
        state.pending = Some(PendingSubscribe {
            attempt_id,
            generation: self.generation,
            origin: SubscribeOrigin::Open,
            waiters: vec![reply],
            buffer: Vec::new(),
            latest_summary: None,
        });
        let can_start = state.wire.is_none();
        if can_start {
            self.start_wire_subscribe(id);
        }
    }

    pub(super) fn close_thread(&mut self, id: &ThreadId, reply: Reply<()>) {
        self.open_threads.remove(id);
        let pending = self.subs.get_mut(id).and_then(|state| state.pending.take());
        if let Some(pending) = pending {
            for waiter in pending.waiters {
                let _sent = waiter.send(Err(Error::ThreadNotOpen(id.clone())));
            }
        }
        self.workspace.unload_thread(id);
        let mut reply = Some(reply);
        let mut start_unsubscribe = false;
        match self.subs.get_mut(id) {
            Some(state) => match &mut state.wire {
                Some(WireOp::Unsubscribe { waiters, .. }) => {
                    if let Some(reply) = reply.take() {
                        waiters.push(reply);
                    }
                }
                None => {
                    if state.active {
                        start_unsubscribe = true;
                    } else if let Some(reply) = reply.take() {
                        let _sent = reply.send(Ok(()));
                    }
                }
                Some(WireOp::Subscribe { .. }) => {
                    if let Some(reply) = reply.take() {
                        let _sent = reply.send(Ok(()));
                    }
                }
            },
            None => {
                if let Some(reply) = reply.take() {
                    let _sent = reply.send(Ok(()));
                }
            }
        }
        if start_unsubscribe {
            let waiters = reply.take().into_iter().collect();
            self.start_wire_unsubscribe(id.clone(), waiters);
        }
        self.prune_sub(id);
        self.publish();
    }

    pub(super) fn start_resubscribe(&mut self, id: ThreadId) {
        if self.live.is_none()
            || self
                .subs
                .get(&id)
                .is_some_and(|state| state.pending.is_some())
        {
            return;
        }
        let attempt_id = self.next_attempt_id();
        let state = self.subs.entry(id.clone()).or_default();
        state.pending = Some(PendingSubscribe {
            attempt_id,
            generation: self.generation,
            origin: SubscribeOrigin::Recovery,
            waiters: Vec::new(),
            buffer: Vec::new(),
            latest_summary: None,
        });
        let can_start = state.wire.is_none();
        if can_start {
            self.start_wire_subscribe(id);
        }
    }

    pub(super) fn start_wire_subscribe(&mut self, id: ThreadId) {
        let Some(client) = self.live.as_ref().map(|live| live.client.clone()) else {
            if let Some(pending) = self
                .subs
                .get_mut(&id)
                .and_then(|state| state.pending.take())
            {
                for waiter in pending.waiters {
                    let _sent = waiter.send(Err(Error::NotConnected));
                }
            }
            self.prune_sub(&id);
            return;
        };
        let details = self.subs.get(&id).and_then(|state| {
            if state.wire.is_some() {
                return None;
            }
            state
                .pending
                .as_ref()
                .map(|pending| (pending.attempt_id, pending.generation))
        });
        let Some((attempt_id, generation)) = details else {
            return;
        };
        if generation != self.generation {
            if let Some(pending) = self
                .subs
                .get_mut(&id)
                .and_then(|state| state.pending.take())
            {
                for waiter in pending.waiters {
                    let _sent = waiter.send(Err(Error::NotConnected));
                }
            }
            self.prune_sub(&id);
            return;
        }
        if let Some(state) = self.subs.get_mut(&id) {
            state.wire = Some(WireOp::Subscribe {
                attempt_id,
                generation,
            });
        }
        let rpc_tx = self.rpc_tx.clone();
        tokio::spawn(async move {
            let result = client
                .call(methods::ThreadSubscribe { id: id.clone() })
                .await;
            let _sent = rpc_tx.send(RpcEvent::Subscribed {
                generation,
                attempt_id,
                id,
                result,
            });
        });
    }

    pub(super) fn start_wire_unsubscribe(&mut self, id: ThreadId, waiters: Vec<Reply<()>>) {
        let Some(client) = self.live.as_ref().map(|live| live.client.clone()) else {
            if let Some(state) = self.subs.get_mut(&id) {
                state.active = false;
            }
            for waiter in waiters {
                let _sent = waiter.send(Ok(()));
            }
            self.prune_sub(&id);
            return;
        };
        let generation = self.generation;
        {
            let state = self.subs.entry(id.clone()).or_default();
            if let Some(WireOp::Unsubscribe {
                waiters: existing, ..
            }) = &mut state.wire
            {
                existing.extend(waiters);
                return;
            }
            if state.wire.is_some() {
                for waiter in waiters {
                    let _sent = waiter.send(Ok(()));
                }
                return;
            }
            state.wire = Some(WireOp::Unsubscribe {
                generation,
                waiters,
            });
        }
        let rpc_tx = self.rpc_tx.clone();
        tokio::spawn(async move {
            let result = client
                .call(methods::ThreadUnsubscribe { id: id.clone() })
                .await;
            let _sent = rpc_tx.send(RpcEvent::Unsubscribed {
                generation,
                id,
                result,
            });
        });
    }

    pub(super) fn apply_thread_change(
        &mut self,
        thread_id: &ThreadId,
        subscription: &SubscriptionId,
        revision: u64,
        change: ThreadEvent,
    ) -> ThreadSync {
        let notice = if let ThreadEvent::Notice { level, message } = &change {
            Some(Notice {
                level: *level,
                message: message.clone(),
                thread_id: Some(thread_id.clone()),
                kind: NoticeKind::Message,
            })
        } else {
            None
        };
        let outcome = self
            .workspace
            .apply_thread_event(thread_id, subscription, revision, change);
        if outcome == ThreadSync::Applied
            && let Some(notice) = notice
        {
            let _sent = self.notices.send(notice);
        }
        outcome
    }

    pub(super) fn note_thread_missing(&self, id: &ThreadId) {
        let _sent = self.notices.send(Notice {
            level: NoticeLevel::Warning,
            message: format!("thread {id} no longer exists"),
            thread_id: Some(id.clone()),
            kind: NoticeKind::ThreadMissing,
        });
    }
}
