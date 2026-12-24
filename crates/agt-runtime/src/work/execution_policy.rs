//! Model-declared scheduling intent; same-identity concurrency is enforced inside admission.
//! Filesystem/branch isolation is handled by Harness `workspace: worktree` instead of resource keys.
use crate::ScheduledTask;
use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Policy {
    pub parallel: bool,
}
impl Policy {
    pub fn validate(&mut self) -> Result<()> {
        Ok(())
    }
}
pub(crate) fn get(db: &Connection, id: &str) -> Result<Policy> {
    let raw: Option<String> = db
        .query_row(
            "SELECT policy FROM work_execution_policy WHERE work_id=?1",
            [id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(raw
        .map(|r| serde_json::from_str(&r))
        .transpose()?
        .unwrap_or_default())
}
pub(crate) fn create(db: &Connection, id: &str, policy: &Policy) -> Result<()> {
    let raw = serde_json::to_string(policy)?;
    db.execute(
        "INSERT OR IGNORE INTO work_execution_policy VALUES(?1,?2,?2)",
        params![id, raw],
    )?;
    let original: String = db.query_row(
        "SELECT requested FROM work_execution_policy WHERE work_id=?1",
        [id],
        |r| r.get(0),
    )?;
    let original: Policy = serde_json::from_str(&original)?;
    if original != *policy {
        bail!("request key reused with different execution policy");
    }
    Ok(())
}
pub(crate) fn set(db: &Connection, id: &str, policy: &Policy) -> Result<()> {
    // Trusted older tasks default to serial; preserve original creation policy on edits.
    db.execute(
        "INSERT OR IGNORE INTO work_execution_policy VALUES(?1,?2,?2)",
        params![id, serde_json::to_string(&Policy::default())?],
    )?;
    db.execute(
        "UPDATE work_execution_policy SET policy=?2 WHERE work_id=?1",
        params![id, serde_json::to_string(policy)?],
    )?;
    Ok(())
}
fn task_policy(db: &Connection, task: &ScheduledTask) -> Result<Policy> {
    match task.work_id.as_deref().filter(|_| !task.work_notification) {
        Some(id) => get(db, id),
        None => Ok(Policy::default()),
    }
}
pub(crate) fn blocker(
    db: &Connection,
    task: &ScheduledTask,
    enabled: bool,
) -> Result<Option<&'static str>> {
    let candidate = task_policy(db, task)?;
    let mut stmt = db.prepare(
        "SELECT record FROM tasks WHERE id!=?1 AND state IN ('evaluating','ready_to_reply','responding')",
    )?;
    let rows = stmt.query_map([&task.id], |r| r.get::<_, String>(0))?;
    for raw in rows {
        let active: ScheduledTask = serde_json::from_str(&raw?)?;
        let other = task_policy(db, &active)?;
        if active.principal == task.principal && !(enabled && candidate.parallel && other.parallel)
        {
            return Ok(Some("identity_busy"));
        }
    }
    Ok(None)
}
