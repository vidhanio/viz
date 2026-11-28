//! Record a continuation's outbox rows in the same transaction as its run end.
//! The receiver deduplicates each wake by the continuation's run ID.

use std::collections::{HashMap, HashSet};

use toasty::Executor;
use viz_protocol::{RunId, RunKind, TaskId, ThreadId};

use super::{
    admission::StoredTaskReceipt,
    runs::{self, StoredRun, StoredRunKind},
};
use crate::{
    error::Error,
    tasks::store::{StoppedTaskRun, StoredFollowUp, StoredTask, StoredWake},
    workspace::decisions::tasks::{self, Receipt, WakeEdge},
};

pub(super) async fn record(
    db: &mut dyn Executor,
    local_env: &str,
    thread: ThreadId,
    run: RunId,
) -> Result<(), Error> {
    let Some(continuation) = runs::read_run(db, thread, Some(run)).await? else {
        return Ok(());
    };
    if continuation.kind != RunKind::Unprompted {
        return Ok(());
    }
    let key = thread.as_uuid().as_bytes().to_vec();
    let fields = StoredRun::fields();
    let start = StoredRun::filter_by_id(run.as_uuid().as_bytes().to_vec())
        .select(fields.prompt_entry())
        .first()
        .exec(db)
        .await?
        .flatten();
    let preceding = if let Some(start) = start {
        StoredRun::filter(
            fields
                .thread()
                .eq(key.clone())
                .and(fields.kind().eq(StoredRunKind::Prompt))
                .and(fields.end_entry().lt(Some(start))),
        )
        .order_by(fields.end_entry().desc())
        .select((fields.id(), fields.status()))
        .first()
        .exec(db)
        .await?
        .map(|(id, status)| Ok::<_, Error>((run_id(&id)?, status.into())))
        .transpose()?
    } else {
        None
    };
    let fields = StoredTask::fields();
    let parents: HashMap<_, _> = StoredTask::filter(fields.parent().eq(key.clone()))
        .select((fields.id(), fields.parent_run()))
        .exec(db)
        .await?
        .into_iter()
        .filter_map(|(id, parent)| parent.map(|parent| (id, parent)))
        .collect();
    let fields = StoredWake::fields();
    let mut edges = Vec::new();
    for (task, wake) in StoredWake::filter(fields.thread().eq(key.clone()))
        .select((fields.task(), fields.run()))
        .exec(db)
        .await?
    {
        if let (Some(parent), Some(wake)) = (parents.get(&task), wake) {
            edges.push(WakeEdge {
                parent: run_id(parent)?,
                wake: run_id(&wake)?,
            });
        }
    }
    for (parent, wake) in runs::steer_edges(db, thread).await? {
        edges.push(WakeEdge { parent, wake });
    }
    let fields = StoppedTaskRun::fields();
    let stopped: HashSet<_> = StoppedTaskRun::filter(fields.thread().eq(key.clone()))
        .select(fields.run())
        .exec(db)
        .await?
        .into_iter()
        .collect();
    let receipts = load_receipts(db, local_env, thread, &key, &stopped).await?;
    let Some((text, owed)) = tasks::continued(&continuation, preceding, edges, receipts) else {
        return Ok(());
    };
    for receipt in owed {
        let task = receipt.task.as_uuid().as_bytes().to_vec();
        let run = run.as_uuid().as_bytes().to_vec();
        StoredFollowUp::upsert_by_environment_and_task_and_run(receipt.environment, task, run)
            .thread(key.clone())
            .text(text)
            .or_ignore()
            .exec(db)
            .await?;
    }
    Ok(())
}

async fn load_receipts(
    db: &mut dyn Executor,
    local_env: &str,
    thread: ThreadId,
    key: &[u8],
    stopped: &HashSet<Vec<u8>>,
) -> Result<Vec<Receipt>, Error> {
    let fields = StoredTaskReceipt::fields();
    let mut receipts = StoredTaskReceipt::filter(
        fields
            .thread()
            .eq(key.to_vec())
            .and(fields.environment().ne(local_env)),
    )
    .select((fields.environment(), fields.task(), fields.run()))
    .exec(db)
    .await?
    .into_iter()
    .map(|(environment, task, run)| {
        Ok(Receipt {
            environment,
            task: TaskId::from_uuid(uuid::Uuid::from_slice(&task).map_err(Error::corrupt)?),
            run: run_id(&run)?,
            stopped: stopped.contains(&run),
        })
    })
    .collect::<Result<Vec<_>, Error>>()?;
    for (task, child_run) in crate::tasks::store::local_receipts(db, local_env, thread).await? {
        receipts.push(Receipt {
            environment: local_env.to_owned(),
            task,
            run: child_run,
            stopped: stopped.contains(child_run.as_uuid().as_bytes().as_slice()),
        });
    }
    Ok(receipts)
}

fn run_id(id: &[u8]) -> Result<RunId, Error> {
    uuid::Uuid::from_slice(id)
        .map(RunId::from_uuid)
        .map_err(Error::corrupt)
}
