//! Bot schedule validation and synchronization.

use std::collections::BTreeSet;

use viz_protocol::Timer;

use super::{
    Error,
    config::{Declarations, Schedule},
    now_ms, parse_recurrence, timers,
};
use crate::store::Store;

fn schedule_error(handle: &str, schedule: &Schedule, message: impl std::fmt::Display) -> Error {
    Error::bot(handle, format!("schedule {:?}: {message}", schedule.name))
}

fn collect_schedule_timers(
    handle: &str,
    schedules: &[Schedule],
    now_ms: i64,
    desired: &mut BTreeSet<viz_protocol::TimerId>,
) -> Result<Vec<Timer>, Error> {
    let mut timers = Vec::new();
    for schedule in schedules {
        if schedule.name.trim().is_empty() {
            return Err(Error::bot(handle, "schedule name must not be empty"));
        }
        if schedule.prompt.trim().is_empty() {
            return Err(schedule_error(handle, schedule, "prompt must not be empty"));
        }
        let cron = parse_recurrence(&schedule.cron)
            .map_err(|error| schedule_error(handle, schedule, &error))?;
        let due_at = timers::next_due(&cron, now_ms)
            .ok_or_else(|| schedule_error(handle, schedule, "no future occurrence"))?;
        let timer = Timer {
            id: timers::schedule_timer_id(handle, &schedule.name),
            bot: handle.to_owned(),
            due_at,
            recurrence: Some(schedule.cron.clone()),
            prompt: schedule.prompt.clone(),
            reply_to: None,
        };
        if !desired.insert(timer.id.clone()) {
            return Err(schedule_error(handle, schedule, "declared twice"));
        }
        timers.push(timer);
    }
    Ok(timers)
}

pub(super) fn validate_schedules(declarations: &Declarations) -> Result<(), Error> {
    let mut desired = BTreeSet::new();
    let now = now_ms();
    for (handle, declaration) in declarations.iter() {
        let _timers = collect_schedule_timers(handle, &declaration.schedule, now, &mut desired)?;
    }
    Ok(())
}

pub(super) async fn sync_schedules(
    store: &Store,
    declarations: &Declarations,
    now_ms: i64,
) -> Result<(), Error> {
    let mut desired = BTreeSet::new();
    let mut timers = Vec::new();
    for (handle, declaration) in declarations.iter() {
        timers.extend(collect_schedule_timers(
            handle,
            &declaration.schedule,
            now_ms,
            &mut desired,
        )?);
    }
    for timer in timers {
        store.upsert_timer(timer).await?;
    }
    for timer in store.list_timers(None).await? {
        if timers::is_schedule(&timer.id) && !desired.contains(&timer.id) {
            store.delete_timer(timer.id).await?;
        }
    }
    Ok(())
}
